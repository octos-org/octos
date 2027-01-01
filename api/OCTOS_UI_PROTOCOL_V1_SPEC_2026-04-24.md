# Octos UI Protocol Spec — 2026-04-24

Status: Octos 3.0 ships **`octos-ui/v2`** (`schema_version = 2`) for
the slim wire surface; the historical `octos-ui/v1alpha1` (`schema_version = 1`)
contract (audited 2026-10-07) is preserved below for 2.x reference and
migration. The historical filename is retained for links; §14 describes
canonical v2 projection payloads within the legacy `octos-ui/v1alpha1` protocol.

> **Octos 3.0 (`octos-ui/v2`) wire contract notice:**
> Octos 3.0 replaces the 2.x wire surface with the slim OUP v2 surface defined
> in [crates/octos-ui-protocol/src/lib.rs](../crates/octos-ui-protocol/src/lib.rs)
> and [crates/octos-ui-protocol/src/types.rs](../crates/octos-ui-protocol/src/types.rs).
> Servers advertise `UI_PROTOCOL_V2 = "octos-ui/v2"` and
> `UI_PROTOCOL_V2_SCHEMA_VERSION = 2` in `config/capabilities/list` (both
> top-level `protocol`/`schema_version` and nested
> `version.{protocol, schema_version, jsonrpc}` together with
> `capabilities_schema_version = 2` and `supported_notifications`) and in
> `server/instance.get` (`protocol`). Legacy 2.x clients expecting
> `octos-ui/v1alpha1` fail fast on capability negotiation with a clear protocol
> mismatch instead of experiencing silent schema breakage.

In Octos 3.0, `turn/interrupt` accepts a session ID and an optional `turn_id`.
When a client supplies `turn_id`, the server cancels only the matching active
turn. A stale ID returns `interrupted: false` and leaves the current turn
running. Omitting the ID targets the session's current turn.

On `turn/start`, omitting `effort` keeps the session's reasoning selection.
An explicit `none`, `low`, `medium`, `high` or `max` sets the override for this
turn and future turns. Servers advertising `turn.effort_default.v1` also accept
`effort: "default"` to clear that override. The same turn uses the profile's
default effort, or the model's default when the profile leaves it unset.

In Octos 3.0, `session/hydrate` and `session/messages_page` can return an
attachment with the exact handle `v2-ref:` and a display filename. Its original
path stays in local history. Clients display the unavailable name as plain
text and exclude it from downloads, previews and resubmission. Only authorized
`up/…` handles can be used in `turn/start`.

In Octos 3.0, servers advertising feature `notebook.v1` support Notebook work
mode (`work_mode: "code" | "chat" | "notebook"` on `session/open` and
`SessionSummary`), source/note management methods (`notebook/source/{list,add,update,remove,search,chunks}`
and `notebook/note/{list,upsert,delete,promote_to_source}`), push notifications
(`notebook/source/updated`, `notebook/note/updated`), turn grounding controls
(`grounding_mode: "strict_sources" | "hybrid" | "open"` and `source_ids[]` on
`turn/start`), and verified inline `citations[]` on `turn/completed` and
`MessageRecord`. In `strict_sources` mode, turns are restricted exclusively to
the read-only `notebook_retrieve` tool over the session's selected sources.
For `turn/start`, omitting `source_ids` uses the session's current selection.
For `notebook/source/search`, omitting it searches all sources in that session.
On either method, an explicit `source_ids: []` selects no sources. Search then
returns no hits and a strict turn declines to answer without calling the model.
When supplied, the filter must be an array of IDs belonging to the requested
session. A queued prompt keeps the grounding mode and source selection it had
when submitted.

Servers advertising `notebook.note_if_unchanged.v1` accept an optional
`if_updated_at` on `notebook/note/upsert`. Supply the existing `note_id` and
the exact `updated_at` timestamp of the version being edited. The server checks
write access and updates the note only if that version is still current.
Each edit or automatic voice append advances `updated_at`. A stale or deleted
note returns a conflict without writing or emitting `notebook/note/updated`.
Clients keep the draft for review. Omitting `if_updated_at` preserves the
original upsert behavior.

Sprint: `coding-green`

This document describes the shared client/runtime boundary used by Octos
clients. Historical milestone notes remain for context; the current wire
contract is defined by the sections below and their referenced amendments.

For how the browser negotiates capabilities and recovers sessions, see the
[octoscode-web protocol integration guide](https://github.com/octos-org/octoscode-web/blob/main/docs/protocol.md).

Protocol types:

- Octos 3.0 OUP v2 Rust types live in [crates/octos-ui-protocol/src/lib.rs](../crates/octos-ui-protocol/src/lib.rs) and [crates/octos-ui-protocol/src/types.rs](../crates/octos-ui-protocol/src/types.rs) (server dispatcher in [crates/octos-server/src/rpc.rs](../crates/octos-server/src/rpc.rs))

Related planning (historical documents, not present in this repository):

- `OCTOS_M9_ISSUE_STACK_2026-04-24.md`
- `OCTOSCODE_ARCHITECTURE_2026-04-24.md`
- `OCTOS_M8_FIX_FIRST_CHECKLIST_2026-04-24.md`

## 1. Goals

`UI Protocol v1` should give Octos clients a first-class interactive boundary for:

- opening or resuming a session
- starting and interrupting turns
- consuming live turn output
- receiving stable tool/task/progress state
- supporting approval, diff preview, and task-output drill-down
- reconnecting without heuristic merge logic

This protocol is not meant to replace every REST route immediately. It is meant to become the authoritative interactive layer while REST remains useful for snapshot hydrate and compatibility.

## 2. Non-Goals

`UI Protocol v1` does not try to:

- replace all existing REST endpoints on day one
- model every internal runtime detail
- freeze the final end-state of the session event ledger
- compensate for known-bad M8 runtime behavior
- provide content isolation between users or profiles on the same machine

Users and profiles on the same host are mutually trusted. Protocol identity,
profile, and session scope checks provide correct routing and consistent state
ownership, not filesystem confidentiality. In solo and same-host gateway
deployments, local file tools, shell commands, shared workspaces, and a cwd
accepted by `session/open` can read files available to the host OS identity;
hydrate refusal `1008` is not a claim of transcript-content isolation.
Deployments that need mutually untrusted content boundaries must use an OS or
container boundary outside this protocol.

External attackers and untrusted inputs remain in scope: revoked or forged
credentials, browser Origin checks, prompt-driven tool use, SSRF, secret
leakage, and host compromise. The same-host trust model does not relax those
controls.

If an M8 runtime surface is still non-authoritative, the protocol should either:

- avoid exposing it yet, or
- mark it clearly as draft/non-authoritative

## 3. Transport

Recommended transport:

- JSON-RPC 2.0 over WebSocket
- JSON-RPC 2.0 over stdio for trusted local-process clients, governed by
  accepted
  [UPCR-2026-016](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_016_STDIO_TRANSPORT.md)

Why:

- request/response fits turn control and approval response
- notifications fit live streaming and task/progress updates
- one long-lived socket is a better fit than stitching together `/api/chat`, `/api/ws`, and SSE

REST remains useful for:

- initial session lists
- artifact/file hydrate
- compatibility during migration

Stdio transport rules:

- `octos serve --stdio` reads one newline-delimited JSON-RPC object per line
  from stdin and writes one newline-delimited JSON-RPC response or notification
  per line to stdout.
- stdout is protocol-only. Logs and diagnostics must go to stderr.
- Stdio is a local trusted transport. It does not carry HTTP headers,
  WebSocket Origin checks, or bearer-token headers.
- Stdio clients must send one complete UTF-8 JSON object per line. Servers and
  clients may reject frames larger than `MAX_TEXT_FRAME_BYTES` with
  `frame_too_large`. Servers must enforce the bound while reading the line,
  not after buffering an unbounded frame.
- A failed stdout write or closed pipe terminates the stdio AppUI connection
  and stops dispatching new requests for that connection.
- Stdio does not define an application heartbeat. Pipe EOF on stdin and write
  failure on stdout are the stdio liveness signals; after either signal the
  server must clean up connection-owned live forwarders and active turns.
- Stdio shares the WebSocket AppUI method surface. A method advertised in
  `supported_methods` must route to the same server handler and return the
  same result/error shape over both transports. Transport-only unsupported
  errors are allowed only for methods omitted from `supported_methods` or
  listed in the checked-in conformance allowlist.
- Stdio clients may send `client_hello` as their first request to negotiate
  the same feature-token set that WebSocket clients normally send through
  `X-Octos-Ui-Features` or the `ui_feature` query parameter.
- Because stdio has no `X-Profile-Id` header, profile-scoped methods resolve
  identity in this order: explicit `params.profile_id`, profile encoded in
  `params.session_id`, profile bound by the most recent successful `session/open`,
  then the server default profile. Clients should pass `profile_id` explicitly
  before `session/open`.

Session-ingress transport rules:

- `/v1/session_ingress/ws/{session_id}` is the second WebSocket route. It
  speaks the same UI Protocol v1 JSON-RPC frames as `/api/ui-protocol/ws`,
  but authenticates with a short-lived, session-scoped work secret instead
  of the dashboard credential. The full walkthrough lives in
  [OCTOS_WORK_SECRET_SESSION_INGRESS.md](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_WORK_SECRET_SESSION_INGRESS.md).
- Credentials: clients send `Authorization: Bearer {session_ingress_token}`.
  WebSocket clients that cannot set headers may fall back to
  `?token={session_ingress_token}`; the server logs that deprecated form
  once the grant validates. The former `_token` and `session_ingress_token`
  query aliases are removed; a request that presents only a removed alias
  is rejected with a remediation message.
- Grants: `octos auth issue-work-secret` writes a SHA-256 grant hash (the
  token itself is never stored) and prints the encoded secret;
  re-issuing for the same session replaces the earlier grant.
  `octos auth revoke-work-secret` revokes one.
- The server revalidates the grant before handling each client text frame
  (not WebSocket ping/pong) and closes the socket with code `1008` when the
  grant no longer validates (revoked, expired, or replaced). There is no
  background revocation watcher. Session-ingress turns remain connection-bound:
  any disconnect, including one with a still-valid grant, interrupts its turns,
  prevents subsequent tool calls, cancels pending approvals/questions, and clears
  remembered authorization scopes. Disconnecting does not revoke the grant.
- Once an ingress text-frame check observes an invalid grant, cleanup cancels
  the retired generation's recursive background task graph across private child
  supervisors, even after parent turns finish. It purges terminal/failure
  continuations across workspaces and interrupts already-admitted automatic
  continuations. Existing browser background work in that profile/session is
  conservatively included; other sessions/profiles are unaffected.
- Authenticated ingress binding and interactive turn admission also observe the
  grant revision. A replaced or invalidated generation is retired before fresh
  work is admitted. Authoritative bind/turn snapshots hold a shared lock on the
  stable `work_secrets.lock` sidecar through observation, background-work
  admission, and ActiveTurn insertion; CLI issue/revoke/reissue uses the
  corresponding exclusive lock across load→modify→rename. Thus a completed
  mutation either precedes the snapshot or follows admission, never lands between
  them. Snapshot lock/read work stays off the global turn-registry lock. If that
  snapshot cannot be read, a bound work-secret caller fails closed; the existing
  non-mutating fallback is limited to callers without an ingress generation.
  A stale
  socket's later text frame or teardown cannot cancel work admitted under a newer
  grant or by a browser after that retirement.
  Queue ticks do not poll grants. Revoking and then disconnecting without another
  text frame, disconnecting before revocation, or leaving a sibling socket idle
  does not by itself trigger background cleanup. Valid-grant disconnect also
  preserves background tasks. Only the socket which detects invalid credentials
  is closed; a silent sibling's foreground turn stays connection-bound until
  its own revalidation or disconnect.
- After an invalid-grant `1008` close or `401` upgrade failure, a newly issued
  work secret is required; reconnecting with the old secret does not restore
  access.
- Already-started native tools may continue to finish or reach their own
  configured timeout, including side effects after turn termination. Connection
  teardown does not provide cancellation of those tool tasks/processes. Ordinary
  dashboard WebSocket turns remain server-owned across disconnects.
- The method surface is confined to the granted session: every
  session-scoped method must carry the granted `session_id`, and
  non-session global methods (for example `session/list`,
  `system/status.get`, `content/*`, `memory/*`, `cron/*`) as well as raw
  non-session-routed requests are refused with `invalid_request`.
- The browser Origin gate that applies to `/api/ui-protocol/ws` upgrades
  also applies to session-ingress upgrades; the work secret authenticates
  and scopes the session independently and does not bypass that gate.

## 4. Versioning

Document edition:

- **Spec edition**: 2026-04-24 (v1, first edition). This date versions the
  *document*, not the wire protocol; the protocol constants below are
  unchanged by documentation edits.
- **Edition history**: material wire-relevant changes are recorded through
  UPCR documents under `docs/` (see §4.1 Change Control), not by bumping
  this date. Purely editorial fixes keep the edition date.

Protocol identifiers:

- `octos-ui/v2` (`schema_version = 2`, `capabilities_schema_version = 2`):
  Octos 3.0 slim wire surface (`UI_PROTOCOL_V2` / `UI_PROTOCOL_V2_SCHEMA_VERSION`
  in [crates/octos-ui-protocol/src/lib.rs](../crates/octos-ui-protocol/src/lib.rs)).
  Incompatible with 2.x payloads; bumping the protocol identifier guarantees
  legacy 2.x clients fail fast with an explicit protocol mismatch instead of
  silently misparsing responses or events.
- `octos-ui/v1alpha1` (`schema_version = 1`): legacy Octos 2.x wire surface
  (deprecated `UI_PROTOCOL_V1`).

Rules:

- incompatible wire changes require a new protocol version
- additive fields are allowed inside one version
- clients should treat unknown fields as ignorable
- clients must not assume unknown enum variants are impossible forever

Opt-in `mcp.elicitation.form_text.v1` enables `mcp/elicitation/respond` and
connection-local `mcp/elicitation/requested` / `mcp/elicitation/closed` events for
one reviewed public text field. See
[UPCR-2026-R8E794D1E](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R8E794D1E_MCP_TEXT_ELICITATION.md).

### 4.1 Change Control

`UI Protocol v1` is a client/runtime contract. No sprint worker, runtime
implementation, TUI implementation, or web implementation may change the wire
contract informally.

Protocol-governed surfaces include:

- protocol identifier and schema/capability version constants
- JSON-RPC method names
- notification names
- command params
- command result payloads
- notification payloads
- enum variants serialized on the wire
- cursor semantics
- approval, diff, task-output, and replay semantics
- capability negotiation and unsupported-capability behavior

Allowed without a change request:

- internal runtime/config types that do not serialize through AppUi/UI Protocol
- server implementation fixes that preserve the same wire contract
- client rendering changes that consume the same wire contract
- documentation clarifications that do not change behavior

Formal change request required:

- any new method or notification
- any new required field
- any new enum variant serialized over the wire
- any semantic change to an existing field
- any approval/diff/task/replay behavior change visible to clients
- any compatibility or capability-negotiation change

Process:

1. Create a change request from
   [OCTOS_UI_PROTOCOL_CHANGE_REQUEST_TEMPLATE.md](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_TEMPLATE.md).
2. Mark it `proposed` and link the related M issue.
3. Review compatibility, capability negotiation, tests, and rollout plan.
4. Mark it `accepted` before code changes land.
5. Update this spec, `octos-core` protocol types, server tests, TUI tests, and
   tmux/e2e tests in the same implementation change.

Executable contract gate:

- [crates/octos-ui-protocol/src/ui_protocol.rs](https://github.com/octos-org/octos/blob/release/v2/crates/octos-ui-protocol/src/ui_protocol.rs)
  contains literal golden tests for the v1 protocol identifier, schema
  versions, JSON-RPC version, command method set, notification method set, and
  representative wire payloads.
- Any change to those golden tests is a protocol contract change unless it only
  fixes a test typo that does not alter the expected wire contract.
- Workers must not update the golden contract tests to make code pass unless
  the related UPCR is already marked `accepted`.

Current M9 sandbox-parity decision:

- `M9.10`, `M9.12`, `M9.13`, and `M9.15` should not require protocol changes.
  They are internal config/runtime/sandbox enforcement work.
- `M9.14` additive approval payload fields are governed by accepted
  [UPCR-2026-001](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_001_TYPED_APPROVAL.md).
  Any additional approval semantics, persistent policy mutation, or non-additive
  field change requires another accepted UPCR.
- `M9.17` workspace/artifact/git pane snapshot payloads are governed by
  accepted
  [UPCR-2026-002](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_002_PANE_SNAPSHOTS.md).
  That UPCR authorizes snapshot hydration only; live pane-update notifications
  require a future accepted UPCR.
- Per-session workspace cwd selection is governed by accepted
  [UPCR-2026-003](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_003_SESSION_WORKSPACE_CWD.md).
  That UPCR authorizes launch/open-time workspace binding only; in-session cwd
  mutation UX or persistent cwd approval policy requires a future accepted UPCR.
- The additive `cancelled` variant on `TaskRuntimeState` (used by the
  `task/updated` notification) is governed by accepted
  [UPCR-2026-004](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_004_TASK_RUNTIME_CANCELLED.md).
  That UPCR carries the `task_supervisor` cancellation lifecycle through to
  the wire so cancelled tasks no longer fall back to `Running` in the UI.
- The additive `task/list`, `task/cancel`, and `task/restart_from_node`
  command methods are governed by accepted
  [UPCR-2026-005](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_005_TASK_CONTROL_RPCS.md).
  That UPCR closes M9 harness audit gap #704 by giving clients first-class
  AppUi RPCs for the supervisor's `cancel` / `relaunch` / task-snapshot
  primitives, gated behind the `harness.task_control.v1` feature flag.
- The additive `is_snapshot_projection: bool` field on the
  `task/output/read` result is governed by accepted
  [UPCR-2026-006](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_006_TASK_OUTPUT_SNAPSHOT_PROJECTION.md).
  That UPCR closes M9 harness audit gap #707 by giving clients a single
  wire-level boolean for snapshot vs. live-tail semantics, independent of the
  open `source` enum and the free-form `limitations[]` registry.
- The additive `reason`, `terminal_state`, and `ack_timeout` optional fields
  on `TurnInterruptResult` are governed by accepted
  [UPCR-2026-008](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_008_TURN_INTERRUPT_TYPED_FIELDS.md).
  That UPCR closes M9 protocol-as-contract audit issue #721 by codifying the
  diagnostic fields the `turn/interrupt` handler has been emitting since the
  protocol shipped. The typed contract is now equivalent to the wire shape;
  the canonical minimal `{ "interrupted": <bool> }` response is preserved.
- The additive `capabilities` field on `SessionOpened` (carrying the
  negotiated `UiProtocolCapabilities` payload) is governed by accepted
  [UPCR-2026-007](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_007_SESSION_OPEN_CAPABILITIES.md).
  That UPCR closes M9 harness audit gap #720 by emitting the negotiated
  method/notification/feature surface in-band so clients no longer have
  to read the spec doc to know which `X-Octos-Ui-Features` tokens the
  server honours. The field is the in-band counterpart to the
  capability-negotiation rules in this section: `supported_features` is
  the intersection of the client's `X-Octos-Ui-Features` request with
  the server's known feature registry; absent header falls back to the
  first-server-slice default.
- The additive `session/hydrate` command (returning the authoritative
  chat-state projection: messages, threads, turns, pending approvals) is
  governed by accepted
  [UPCR-2026-009](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_009_SESSION_HYDRATE.md),
  gated behind the `state.session_hydrate.v1` feature flag.
- The additive `thread/graph/get` command (lifting the in-memory
  `Session::threads()` partition onto the wire so clients no longer
  reconstruct grouping from message-ordering heuristics) is governed by
  accepted
  [UPCR-2026-010](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_010_THREAD_GRAPH_GET.md),
  gated behind `state.thread_graph.v1`.
- The additive `turn/state/get` command (deterministic turn lifecycle
  introspection backed by the active-turn registry AND a durable ledger
  projection) is governed by accepted
  [UPCR-2026-011](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_011_TURN_STATE_GET.md),
  gated behind `state.turn_state_get.v1`. Returns `state: "unknown"`
  rather than an error for missing turns.
- `message/persisted` (UPCR-2026-012) and the original v1 projection
  (UPCR-2026-014) are historical contracts. The shipped server delivers
  canonical `projection/envelope` v2 on every connection, suppressing raw
  source lifecycle notifications. See §14 for payloads, terminal semantics,
  and the remaining v2 hydration capability.
- The additive stdio AppUI transport is governed by accepted
  [UPCR-2026-016](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_016_STDIO_TRANSPORT.md).
  It changes only framing and process launch. Method names, params, results,
  notifications, errors, and capability semantics remain shared with the
  WebSocket transport.
- The additive runtime/auth/LLM-profile inspection methods
  (`config/capabilities/list`, `session/status/read`, `auth/*`,
  `profile/llm/*`, `mcp/status/list`, `tool/status/list`) are governed by
  accepted
  [UPCR-2026-017](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_017_RUNTIME_PROFILE_INSPECTION.md).
  They let TUI and other non-web clients render dashboard-equivalent login,
  provider, model, MCP, tool, and runtime status from server truth.
- The additive local solo onboarding and permission-policy inspection methods
  (`profile/local/create`, `permission/profile/list`,
  `permission/profile/set`, and the extended `session/status/read` runtime
  policy stamp) are governed by accepted
  [UPCR-2026-018](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_018_LOCAL_SOLO_ONBOARDING_AND_POLICY.md).
  They let local clients create a no-OTP solo owner profile and render the
  server's effective sandbox/approval/filesystem/network policy.
- The additive backend-owned review workflow method (`review/start`) is
  governed by
  [UPCR-2026-019](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_019_AGENT_SUPERVISION.md),
  gated behind `review.start.v1`. It starts a product-level review workflow
  that the backend implements with native/CLI/MCP specialist agents. It is
  not a generic UI-side subagent scheduler.
- The additive coding tool contract inspection fields on `tool/status/list`
  and `session/status/read` are governed by proposed
  [UPCR-2026-020](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_020_CODEX_TOOL_PARITY.md).
  They let clients verify that the backend exposes Codex-compatible
  model-visible coding tools without letting clients invoke those tools
  directly.
- The additive backend context lifecycle surface (`context.lifecycle.v1`,
  `context` and `context_state` on `session/open`, `session/hydrate`,
  legacy REST-bridge `session/status.get`, AppUI `session/status/read`,
  `turn/state/get`, and context lifecycle notifications) is governed by the
  M16 context-manager workstream
  (`OCTOS_CONTEXT_MANAGER_GAP_CONTRACT` — historical document, not present
  in this repository).
  It lets AppUI clients inspect the server-owned prompt context generation,
  transcript hash, checkpoint, compaction, and recovery state without
  reconstructing it from chat rows.
- The additive structured mid-turn user-question surface (the
  `user_question/respond` command, the `user_question/requested` notification,
  the `questions[]` / `answers[]` payloads, and the new `question_id`
  correlation id) is governed by proposed
  [UPCR-2026-023](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_023_ASK_USER_QUESTION.md),
  gated behind the `user_question.v1` feature flag. It is the codex/Claude
  `AskUserQuestion` shape implemented as "approval + choices + free-text": the
  agent tool blocks the turn at a deterministic tool boundary (mirroring
  `approval/requested`), the server emits `user_question/requested`, the client
  renders a single/multi-select picker plus a free-text "Other", and
  `user_question/respond` resumes the waiting tool. A turn interrupt cancels
  pending questions; a client lacking the capability receives the agent tool's
  structured-metadata/generic-text fallback instead of a blocking question. See
  [docs/design/ask-user-question-2026-06-03.md](https://github.com/octos-org/octos/blob/release/v2/docs/design/ask-user-question-2026-06-03.md).
- The additive manifest-declared skill action surface
  (`skill/action/list`, `skill/action/invoke`, and the `skill.actions.v1`
  capability feature) is governed by accepted
  [UPCR-2026-044](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_044_SKILL_ACTIONS.md).
  It lets clients render and invoke skill-owned UI actions without gaining a
  generic AppUI tool-call primitive. Skill manifests own the action id, input
  schema, UI hints, bound backend tool, and any file-materialization mode.
- The additive skill action background-job surface
  (`skill/action/job/list`, `skill/action/job/read`, the
  `skill/action/job/updated` notification, and the `skill.action_jobs.v1`
  capability feature) is governed by accepted
  [UPCR-2026-045](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_045_SKILL_ACTION_JOBS.md).
  It lets clients observe manifest-declared background actions through generic
  projections of persisted supervised tasks. It does not introduce
  notebook-specific routes or a generic client-selected tool-call primitive.
- The optional `client_commands` param of `session/open` (its per-open
  lifecycle, release on disconnect, and server-side name filtering) is
  governed by accepted
  [UPCR-2026-037](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_037_CLIENT_COMMANDS.md).
  The param is ungated and the request records the contract as shipped; it
  changes no wire shape.
- The additive `accepted_client_commands` field on `SessionOpened`, which
  echoes the `client_commands` names the server accepted, is governed by
  accepted
  [UPCR-2026-038](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_038_ACCEPTED_CLIENT_COMMANDS.md).
  The field is ungated.
- The additive `tool_call_id`, `tool_name` and `tool_calls` fields on
  `session/hydrate` message rows (and on `session/rollback`'s trimmed thread),
  which name a tool row's call and tool, are governed by accepted
  [UPCR-2026-039](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_039_HYDRATED_TOOL_CALL_IDENTITY.md).
- `UPCR-2026-086` — hydrated tool-result outcome (`is_error`), accepted, see
  [UPCR-2026-086](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_086_HYDRATED_TOOL_RESULT_OUTCOME.md).
  The fields are ungated.

## 5. Identity Model

These ids need to be stable and client-visible:

- `session_id`
  Uses Octos session identity. For now this can map to existing `SessionKey`.
  Profile-qualified local TUI/coding sessions use
  `{profile_id}:local:{client_id}#{topic}`; `local` is a recognized channel
  name for profile extraction, so stdio clients can recover profile scope from
  `session_id` after the initial `session/open`.
- `turn_id`
  One user-visible interaction turn. This is the primary correlation id for live output.
- `tool_call_id`
  One tool execution inside a turn.
- `approval_id`
  One approval request lifecycle.
- `preview_id`
  One diff preview lifecycle.
- `task_id`
  One background or delegated task.
- `output_cursor`
  A resumable cursor or offset into task output.
- `event_cursor`
  A resumable position in the ordered protocol event stream.

Current Rust types for `turn_id`, `approval_id`, `preview_id`, `output_cursor`, and `event_cursor` live in [ui_protocol.rs](https://github.com/octos-org/octos/blob/release/v2/crates/octos-ui-protocol/src/ui_protocol.rs).

### 5.1 M9-γ projection identity (UPCR-2026-014)

Canonical projection identity is `(thread_id, seq)` within a routed session.
`turn_id` correlates the foreground turn; a background child names its parent
in the payload. `client_message_id` reconciles optimistic user messages.
Durable `message_id` coalesces hydrated transcript rows with persisted
assistant/background envelopes. The session ledger `cursor` is a separate
resume position. See §14 for their exact shapes and lifetimes.

## 6. Envelope Model

Client commands are JSON-RPC requests.

Server notifications are JSON-RPC notifications.

The shared [frame codec](https://github.com/octos-org/octos/blob/release/v2/crates/octos-ui-protocol/src/app_ui_codec.rs) accepts
one compact, single-line JSON object per frame, with `jsonrpc: "2.0"`.
Batch arrays and embedded literal line breaks are not supported. Stdio strips
one trailing LF or CRLF before applying the same validation. The text-frame
limit is 1 MiB (`MAX_TEXT_FRAME_BYTES`).

Request and success-response `id` values must be strings; numeric and null
request ids are rejected. Notifications omit `id`. Error responses carry a
string id, or null when no request id can be associated with the failure.
The shipped codec reports JSON/framing/id/shape errors as `parse_error` and
an absent or unsupported `jsonrpc` version as `invalid_request` (see §10).

The logical command/event names below mirror the current wire inventory:

- command source of truth:
  `crates/octos-ui-protocol/src/ui_protocol.rs::UI_PROTOCOL_FIRST_SERVER_METHODS`,
  `crates/octos-server/src/api/oup/constants.rs::APPUI_EXTRA_METHODS`, and the
  assembled server method table in
  `crates/octos-server/src/api/oup/rpc_autonomy.rs::ui_protocol_server_supported_methods`
  (which also includes `notification_rpc::METHODS` and
  `crates/octos-ui-protocol/src/im_group_bindings.rs::METHODS`)
- notification source of truth:
  `crates/octos-ui-protocol/src/ui_protocol.rs::UI_PROTOCOL_NOTIFICATION_METHODS`
- executable route inventory: the dispatcher's supported-methods admission in
  `crates/octos-server/src/api/oup/rpc_autonomy.rs::ui_protocol_server_supported_methods`
  and the WS/stdio router in `crates/octos-server/src/api/ui_protocol_transport.rs`
  and `crates/octos-server/src/api/oup/driver.rs` (admission is
  enforced there). The former `e2e/fixtures/appui-conformance/` Core-side
  fixture was deleted by #3514 and is **historical only** — no longer an
  executable contract; fixture replay now lives on the octoscode-web side
  (T-0929 decision).
- human-readable wire inventory:
  `api/OCTOS_UI_PROTOCOL_WIRE_INVENTORY_2026-05-24.md`

Commands:

Session, turn, and approval core:

- `session/open`
- `session/hydrate` (gate `state.session_hydrate.v1`, accepted `UPCR-2026-009`)
- `session/rollback` (conversation-only rewind; drops the last N user turns and
  re-projects the trimmed thread exactly like `session/hydrate`; #1516)
- `session/fork` (branch a session into a new one with copied history; #1613)
  An attested workspace- and profile-scoped `session/list` row for an explicit
  fork may include `fork_origin: {parent_session_id, copied_messages, after_turn?}`.
  The count is the number of messages copied at creation. The optional ordinal
  counts user-rooted turns in the original parent at the fork boundary, even
  when only a suffix was copied. Zero is a known boundary before any user turn.
  The child's meta line records the parent's creation timestamp with this origin.
  Return the origin only while the same parent incarnation is visible in that
  listing. Global listings and historical rows lacking this record omit it.
  A scoped result sets `fork_origins_complete: true` when this check has run,
  even when no visible edges remain. Clients can then discard stale local fork
  receipts without losing same-client fallback on an older server.
- `session/btw` (quick aside question answered while the current turn runs; #1609)
- `session/append_message` (record-only history write: appends one row without starting
  a turn, accepted `UPCR-2026-042`)
  — `session.append_message.full_history_retry.v1` additionally guarantees retry
  lookup outside the resident history window and the original thread receipt.
  — `session.append_message.participant.v1` (UPCR-2026-053) acknowledges an
  optional `participant` label on user/assistant records; memory extraction keeps
  shared experiences and one-participant requests scoped to that participant.
- `session/compact` (force a context-compaction pass on the session now; the manual `/compact` command).
  Manual and automatic compaction use the same session model selection: a
  peer's configured model lane (also for its request-context sessions), otherwise
  the profile primary provider. This selects the model, endpoint, credentials,
  and context-window budget together; compaction has no separate provider
  configuration. Missing or unbuildable peer lanes retain the turn path's
  primary-provider fallback. Heuristic mode makes no model call, and manual
  compaction remains deferred while a turn is active.
- `session/compact/mode/set` (per-session LLM-vs-heuristic compaction mode; the `/context` menu)
- `turn/start`
- `turn/interrupt`
- `voice/admit` (advertised by `voice.asr_admission.v1`; ASR-only preflight for uploaded
  audio. Returns `status: speech` with a 120-second, session/turn/audio-scoped
  single-use `admission_id`, or `status: no_speech`. It never starts an LLM
  turn and sibling text/image inputs cannot override `no_speech`.)
- `voice/commit_admission` (advertised by `voice.asr_admission.v1`; atomically consumes a
  speech admission, optionally interrupts `supersedes_turn_id`, and starts the
  admitted turn without repeating ASR. Same-turn retries are idempotent;
  changing the session, turn id, or audio references is rejected.)
- `turn/steer` (mid-turn prompt injection into the ACTIVE turn, codex
  app-server parity. Params `{session_id, expected_turn_id?, input}`,
  result `{turn_id, steered}`. With a live turn the text input items are
  pushed into that turn's pending-input buffer under the active-turns
  registry lock; the agent loop drains them FIFO at its next iteration
  boundary — before the next LLM call — as plain `role: user` messages
  with no wrapper text, persisting each through the canonical session
  path so the standard v2 `UserMessage` envelope announces the fold-in.
  Pending input is checked before each serial tool admission and each new
  batch: tools already running finish, while unstarted calls receive explicit
  not-executed results so the model can reconsider them after reading the input.
  Already-admitted parallel calls settle before the next model request.
  New input wakes a pending streaming model request: emitted text and observed
  usage are retained, unexecuted tool arguments are discarded, and sampling
  resumes with the new input in the SAME turn (no terminal or second start);
  a steer landing after the model's final answer forces one more round
  in the SAME turn. Returns `steered: true` + the ACTIVE turn id. An
  `expected_turn_id` naming a different turn → `invalid_params`; a live
  non-steerable turn (review/fixture) → `invalid_request`. With no live
  turn the call falls back to the ordinary `turn/start` admission and
  returns `steered: false` + the NEW turn id. Raw server-handled method
  — session-ingress credentials cannot call it, and steering is NOT an
  interrupt: `turn/interrupt` stays the separate cancel op)
- `turn.steer_active_only.v1` (opt-in feature, `UPCR-2026-RB85220B5`): `turn/steer` accepts
  `require_active: true` together with `expected_turn_id`. When the expected
  turn is no longer active it returns `invalid_request` and never starts a
  replacement turn, even if completion races the request. Omitting the flag
  retains the legacy idle fallback. Clients must negotiate this capability
  before relying on the precondition; older servers ignore unknown fields.
  The slim WebSocket server accepts text items only. Use the server-issued
  `trn_<32 hex digits>` from `turn/start` or the active turn snapshot. The
  caller must have session write access and own the admitted turn. The turn
  keeps its original tools, permissions, sources and model settings.
- `runtime.host_scoped_profile.v1` (`UPCR-2026-RB85220B5`): `serve --stdio --host-scoped-profile ID`
  reports this capability only when its profile bootstrap is restricted to ID
  and automatic hooks, MCP, plugins, and saved background work are disabled.
  The mode requires a separate instance directory and `--no-network`. It does
  not provide OS process isolation or grant tool authority: the host must
  enforce those independently. Older binaries reject the startup flag.
- `runtime.host_scoped_workspace_io.v1`: host-scoped sessions fail closed
  without a workspace scope and use component-wise confined opens for native
  text read, write, and edit operations. The host must still confine processes
  and authorize the exact tool set; other native filesystem tools have not
  acquired this guarantee.
- `runtime.host_scoped_search.v1`: in host-scoped sessions, `list_dir`, `glob`,
  and `grep` open each workspace component without following symbolic links.
  Search is bounded in depth, entries, file size, total bytes and results.
  The host must still authorize the tools and provide process confinement.
- `runtime.host_scoped_vision.v1`: host-scoped `view_image` reads through
  component-wise confined opens and snapshots authorized image bytes before
  giving them to the model. The host must provide process confinement.
- `runtime.host_patch_worker.v1`: this executable has a profile-free internal
  patch worker for a host to invoke with a bounded JSON line. It does not
  confine itself: the host must provide a workspace-only OS sandbox, supervise
  its process tree, and bind it to the authorized session and activity.
- `runtime.host_scoped_web.v1`: host-scoped search does not use the profile's
  private SearXNG endpoint; web fetch uses the standard per-hop SSRF checks.
  The embedding host must clear ambient `SEARXNG_URL` and authorize web tools.
- `turn/state/get` (gate `state.turn_state_get.v1`, accepted `UPCR-2026-011`;
  additive `running` certainty field `UPCR-2026-031`)
- `thread/graph/get` (gate `state.thread_graph.v1`, accepted `UPCR-2026-010`)
- `approval/respond`
- `approval/scopes/list` (approval-scope discovery; first-server slice)
- `approval/scopes/revoke` (UPCR-2026-R3F8ED0A0: per-entry revocation of a remembered approval scope; first-server slice)
- `user_question/respond` (gate `user_question.v1`, proposed `UPCR-2026-023`)
- `permission/profile/list`, `permission/profile/set`
  (accepted `UPCR-2026-018`)
- `diff/preview/get`

Task and harness control:

- `task/output/read`
- `task/list` (capability-gated `harness.task_control.v1`, accepted `UPCR-2026-005`)
- `task/cancel` (capability-gated `harness.task_control.v1`, accepted `UPCR-2026-005`)
- `task/restart_from_node` (capability-gated `harness.task_control.v1`, accepted `UPCR-2026-005`)
- `task/artifact/list`, `task/artifact/read`
  (capability-gated, canonical aliases of `agent/artifact/*`; #965 / accepted `UPCR-2026-019`)

Supervised review and M15 agent/goal/loop autonomy (capability-gated, accepted
`UPCR-2026-019` / `UPCR-2026-021`):

- `review/start`
- `agent/list`, `agent/status/read`, `agent/output/read`,
  `agent/artifact/list`, `agent/artifact/read`, `agent/interrupt`, `agent/close`
- `session/goal/get`, `session/goal/set`, `session/goal/clear`,
  `session/goal/operator_transition`
- `loop/create`, `loop/list`, `loop/delete`, `loop/pause`, `loop/resume`,
  `loop/fire_now`
- `monitor/create`, `monitor/list`, `monitor/pause`, `monitor/resume`,
  `monitor/delete`

Router (Wave4-A):

- `router/set_mode`, `router/get_metrics`

Cross-project history (raw AppUI, advertised in `supported_methods`):

- `session/history/search` (scoped visible conversation text, UPCR-2026-R0181EB25)
- `session/history/list` (UPCR-2026-040 — authorized profile and known project stores)

Private IM notifications are available on authenticated interactive WebSockets.

- `notification/get` returns the revision, subscription, eligible private destinations and recent delivery receipts for an owned session reference or cron job.
- `notification/set` compares the revision and accepts a subscription or explicit null to revoke.
- `notification/resolve` rechecks the event's current owner before returning its navigation details.

An approval opened from a notification carries `notification_event_id` on
`approval/respond`. The server checks its deadline while deciding the pending
approval. See the [subscription and delivery contract](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R541523F1_NOTIFICATION_SUBSCRIPTIONS.md).

Workspace group binding management uses an owned workspace `session_ref` on
the same authenticated interactive WebSocket. `im/group_binding/list` returns
the collection revision, binding page, pending pairings and eligible private
destinations. `im/group_binding/pair` creates a challenge that the owner sends
as `/octos-pair <challenge>` while mentioning the selected bot in the group.
`im/group_binding/set` accepts exactly one of `pairing_id` and `binding_id`,
the complete member roster and the expected collection revision.
`im/group_binding/revoke` also compares that revision. All three mutations
take an idempotency key. See the [group binding UPCR](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R2CD7A8C6_GROUP_WORKSPACE_BINDINGS.md).

M12 Phase-D auxiliary REST→WS surface (all gated `auxiliary.rest_to_ws.v1`):

- `session/list`, `session/snapshot`, `session/messages_page`,
  `session/status.get`, `session/files.list`, `session/tasks.list`,
  `session/workspace.get`, `session/title.set`, `session/delete`
- `session/delivered_text/open` and `session/delivered_text/save` (gate
  `session.delivered_text.edit.v1`, UPCR-2026-R36BA863C). On a local Unix
  WebSocket, a confirmed writable Chat can edit a delivered Markdown or CSV
  original when Core can coordinate its writers. An identical save returns
  its durable receipt across reconnects and permission changes. Clients that also
  negotiate `session.delivered_text.html.v1` can open and save HTML source with
  the same conditions ([HTML extension](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R7A4DF6A5_DELIVERED_HTML_SOURCE.md)). See the
  [edit contract](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R36BA863C_DELIVERED_TEXT_EDIT.md).
- `session/pending/list` and the `session/pending/updated` notification (gate
  `session.pending.v1`): one cross-session inbox of pending approvals,
  questions, failed turns and delivered files. See the
  [inbox UPCR](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R4F86D414_SESSION_PENDING_INBOX.md).
- `session/turn_commit/prepare`, `session/turn_commit/apply` (gate `session.turn_commit.v1`, UPCR-2026-RF89F478A)
- `session/files/read` (gate `session.files.read.v1`, accepted `UPCR-2026-057`)
- `workspace/list`, `workspace/register`, `workspace/get`, `session/create` (gate `workspace.session_refs.v1`, accepted `UPCR-2026-060`)
- `catalog/bootstrap` (gate `catalog.bootstrap.v1`, UPCR-2026-R9631FCFB)
- `session/chat/create` (gate `session.chat_workspace.v1`, UPCR-2026-R1EFC56A3)
- `system/status.get`
- `im/status/get` (UPCR-2026-R0181A057)
- `content/list`, `content/delete`, `content/bulk_delete`
- `memory/overview`, `memory/entity`, `cron/create`, `cron/delete`, `cron/list`, `cron/toggle`
- `memory/search`, `memory/load`, `memory/ingest`, `memory/request`,
  `memory/promote` (Recall/Knowledge index —
  `docs/adr/personal-memory-tiers.md`; auth-bound like `memory/overview`,
  refused for session-ingress credentials)
- `memory/records`, `memory/record_sources`, `memory/record_delete` (profile Recall index, UPCR-2026-RB971189D)
- `memory/entries`, `memory/edit`, `memory/delete` (synchronous, model-free
  MEMORY.md entry list/edit/delete, UPCR-2026-RD1002E7E; auth-bound like
  `memory/request`, refused for session-ingress credentials)

Launch (per-project session UX, gated `session.workspace_cwd.v1`):

- `launch/resolve`. UPCR-2026-081 confines an authenticated user's folder scan,
  sticky/default candidates, and explicit profile to that identity. An absent or
  disabled authenticated profile returns `no_profile` without a resolved or
  existing id rather than a launch-activation target; manual `session/open`
  behavior for disabled profiles is unchanged. Admin implicit launches follow
  the admin-owned sticky rule in UPCR-2026-076. A user-owned replacement marker
  is ignored on the next implicit admin resolve, which falls back to the
  admin/default profile (for example non-default `zbeta`, resuming it if its
  store exists or otherwise offering `cross_profile`). Stdio has no
  authenticated scope and retains the generic sticky path without inheriting a
  prior session/open binding or the admin-owned-only marker rule.

Smart-home bridge integration (gated `smart_home.v1`; auth-bound — omitted
from the stdio capability set and reported unsupported per § stdio policy,
same as `memory/overview` / `cron/list` above):

- `smart_home/status.get`, `smart_home/device.list`,
  `smart_home/device.command`, `smart_home/camera.stream_start`,
  `smart_home/camera.stream_stop`

Runtime, auth, profile, and onboarding inspection (server-handled
`APPUI_EXTRA_METHODS`):

- `config/capabilities/list` (accepted `UPCR-2026-017`)
- `client_hello` (accepted `UPCR-2026-016`)
- `profile/local/create` (accepted `UPCR-2026-018`)
- `profile/list`, `profile/set_default`, `profile/delete` (gate
  `profile.manage.v1`; server-owned profile listing, default pointer
  selection, and non-`_main` profile deletion with live runtime invalidation,
  replacing direct client mutations of `~/.octos/profiles/*`)
- `server/shutdown` (accepted `UPCR-2026-032`; stops the serving process
  through the same graceful path as SIGINT; advertised and callable only on a
  local `--solo` HTTP serve, never to session-scoped connections, otherwise
  typed `server_shutdown_unavailable`; never on `octos serve --host-managed`,
  `UPCR-2026-036`)
- `session/status/read` (accepted `UPCR-2026-017`)
- `session/execution_environment/read` (gate `session.execution_environment.v1`, proposed `UPCR-2026-067`)
- `auth/status`, `auth/send_code`, `auth/verify`, `auth/me`, `auth/logout`
  (accepted `UPCR-2026-017`; `auth/me` and `auth/logout` are omitted from the
  stdio capability set and return typed `auth_unavailable` per § stdio policy)
- `profile/llm/catalog`, `profile/llm/list`, `profile/llm/upsert`,
  `profile/llm/select`, `profile/llm/delete`, `profile/llm/test`,
  `profile/llm/fetch_models` (accepted `UPCR-2026-017`)
- `profile/sub_providers/list`, `profile/sub_providers/upsert`,
  `profile/sub_providers/remove` (named provider lanes for per-node pipeline
  routing — e.g. `deep_research`'s isolated `cheap`/`strong` lanes)
  Research lanes with omitted `api_key_env`, `base_url`, or `api_type` inherit
  those fields from the matching saved chat provider route. Explicit overrides
  win; a different endpoint does not inherit a route's custom credential.
  Without a matching route, the lane uses its own provider defaults.
- `snapshot/list`, `snapshot/restore` (#1768 workspace snapshot undo: list
  the session workspace's pre-mutation undo points; restore rolls the
  workspace back — refused while a turn is in flight, itself undoable via
  the automatic pre-restore snapshot). Each WS turn also records one
  round-level undo point labelled `pre-turn <turn_id>` before the agent runs
  (UPCR-2026-R9E457C4A); `snapshot/list` rows carry an optional `turn_id`
  field (absent, not null, for other labels) so clients can map a round to
  its undo point. The capability remains opt-in (`snapshots.enabled`) and
  default OFF; `snapshot/list` reports `enabled`/`available` honestly when
  it is off or git is unavailable.
- `storage/usage`, `storage/cleanup/preview`, `storage/cleanup/apply`
  (UPCR-2026-R9F618644 storage accounting and plan-bound, operator-confirmed
  cleanup; usage returns per-category nonnegative logical bytes or null with
  a reason — never filenames or content; preview enumerates the eligible set
  server-side and returns a 10-minute opaque `plan_id`; apply revalidates
  identity/scope/expiry under the same lifecycle and turn gates, never
  deletes outside the plan, and replays the original result on retry).
- `peer/prepare` (#1800 peer-agent spin-off staging: writes the durable task
  brief under the profile data dir (`peers/<slug>/brief.md`) and optionally
  creates a fenced git worktree on branch `peer/<slug>`; returns
  `{slug, topic, brief_path, cwd, worktree_branch?, profile_id}`. Pure
  resource staging; a stored profile is sufficient even before its runtime
  is bootstrapped. The client then opens the peer session and starts the
  kickoff turn through the ordinary `session/open` + `turn/start`; #1801 v2
  adds `n` (1..=8) for fleet staging — N suffixed slugs from ONE brief, the
  scalar result fields mirror the first peer and `peers: [...]` carries all;
  optional positive `token_budget` sets a cumulative per-peer limit for every
  staged member and is echoed in each result entry. The limit persists by peer
  slug across session reconnects. Usage is charged after each turn, so one
  turn can overshoot; later turns end with `peer_token_budget_exceeded`.)
  Generated slugs use lowercase ASCII alphanumerics and hyphens, capped at
  64 bytes including any numeric collision suffix. Titles or names without
  ASCII alphanumerics (including Chinese and emoji) use a stable `peer-<hex>`
  handle; display names and briefs retain their original text. Unnamed peers
  suffix collisions; explicitly named peers reject duplicates. Clients must
  use the returned slug/topic rather than derive them from display text.
  Servers advertising `peer.prepare.inputs.v1` accept an optional `inputs`
  array for ordinary peers of an open owning `session_id`. Use the workspace
  of that session. Each entry is a relative path or a
  `{path, kind?, required?, sha256?}` declaration, as in `peer_handoff`.
  Every member of the staged group receives the same declarations. Each
  peer resolves the files in its own checkout with its own read permissions
  on its first turn. Host-owned/resumed app peers reject nonempty declarations.
  Clients requiring delivery must check the feature before sending the field
  because older servers can ignore it.
- `peer/prepare` host-owned app peers (accepted `UPCR-2026-034`, additive
  fields; a server that lists `peer/context/open` honors them): optional
  `model` names a configured `sub_provider` lane exactly like
  `peer_handoff`'s `model` (unknown lane: `model_note`, primary model);
  optional `memory_namespace` marks a host-owned app peer — requires
  `session_id` (the owning system-agent session, persisted as originator),
  exactly one name and no `worktree`; `cwd` is the app's host-owned
  workspace, or, when omitted, a kernel-provisioned
  `<data_dir>/app-workspaces/<namespace>` (for remote hosts); binds every session of the peer to that workspace and to
  the namespace's memory stores (capture, retrieval, prompt injection;
  never the profile's own memory); optional `resume: true` returns an
  existing peer with the same originator, namespace and workspace
  (`resumed: true`, requires `host_token`) instead of refusing the name.
  Result entries add `model` (`{lane, provider?, model?}`, the effective
  choice), `model_note`, `memory_namespace`, `resumed` and `host_token`
  (minted once at creation; required for every later control call on the
  peer). A binding whose namespace or workspace nests with another app
  peer's is refused. A host-owned app peer's tool approvals are answered
  only by the person through the host (`approval/respond`): the owning
  system agent is not woken for them, `peer_list` does not offer them, and
  `peer_respond` refuses them; it still answers the peer's questions.
  Typed `data.kind`: `peer_originator_mismatch`,
  `peer_host_token_mismatch`, `peer_binding_mismatch`,
  `peer_binding_conflict`, `peer_closed`.
- `peer/model/set` (accepted `UPCR-2026-034`: the peer's originator sets or
  clears (`model: null`) its configured model lane; `{session_id, peer,
  model}` → `{slug, profile_id, model, applies: "next_turn"}`; an unknown
  lane is refused with `peer_model_unknown` and changes nothing; the profile
  default is untouched)
- `peer/host/rotate` (accepted `UPCR-2026-071`: rotate a host-owned app
  peer's host token. `{name, session_id, profile_id, old_token}` →
  `{slug, profile_id, token}`. The owner presents the CURRENT token
  (`peer_host_token_mismatch` otherwise); the kernel mints a fresh token,
  persists the new digest atomically inside the same staging lock as
  `peer/prepare` (a concurrent rotate loses with a mismatch), and the old
  token stops matching immediately; the new token appears only in this
  result and is never logged. A closed peer refuses (`peer_closed`); a
  torn write fails closed (`peer_binding_write_failed`) with the previous
  digest intact)
- `peer/context/open`, `peer/context/close` (accepted `UPCR-2026-034`: bound
  request contexts of a host-owned app peer. `{session_id, peer,
  context_id, cwd?}`; open returns the kernel-minted `session_id`
  (`<originator base>#peerctx-<slug>.<context_id>`), `cwd` (inside the
  peer's workspace, default `contexts/<context_id>`), the child
  `memory_namespace` (`<peer ns>/ctx-<context_id>`), the peer's `model` and
  `created`; idempotent while open. Optional `share_history {last_n?
  (default 20, max 50), max_bytes? (default 16384, 1024..=65536)}`, from
  the peer's host connection only (`share_history_host_only`), opens the
  person's lane of the peer (amended 2026-09-29): it runs in parallel with
  the peer's own session, each lane's turns are shown the other's recent
  user/assistant text rows as a read-only prompt block that is never
  persisted (including the other lane's running turn: its request, its
  streamed text so far and a `[turn status]` line such as `waiting for
  approval: <tool>`), its turns are labelled `person` by default, and each of its
  turns publishes a round on the peer's blackboard (`origin:`, `context:`).
  Fixed at creation (`peer_binding_mismatch` on a changed re-open). Close marks the binding closed and
  interrupts the context's in-flight turn; a closed or never-opened
  context session is refused at `session/open` and at every `turn/start`
  (`session_binding_closed`), and its id is never reopened. Typed
  `data.kind`: `peer_not_host_bound`, `peer_context_closed`,
  `peer_context_not_found`, `peer_context_workspace_escape`)
- `peer/tools/register` (accepted `UPCR-2026-035`: the host declares a
  host-owned app peer's app tools and the generic kernel tools it may use;
  without `peer`, the tools of the host SESSION `session_id` itself (e.g.
  the system agent's conversation; credential: the host token of an app
  peer that session prepared; only the registering connection's turns get
  them, calls carry `caller.kind: "system"`, and the set lives as long as
  that connection);
  `{session_id, peer?, host_token, tools?, generic_tools?, if_version?,
  call_timeout_ms?, approval_ttl_secs?, max_result_bytes?}` (`tools` are
  the app bundle's `tools.json` entries: `name`, `description`,
  `input_schema`, `output_schema?`, `risk`, `background?`, `outward?`,
  `confirm?` `host`|`app`) →
  `{slug, version, previous_version, tools, generic_tools, applies:
  "next_turn"}`. Replaces the set atomically; from the next turn every
  session of the peer and of its request contexts ADDS those app tools to
  the peer's usual kernel tools (exactly `generic_tools` of them when the
  host sets that list), but only for turns on the peer originator's base key
  that are driven by the registering connection; any other turn on those
  topics gets no tools (hosts must drive the peer's turns on that
  connection). App tool calls are sent to the registering connection as the
  server notification `peer/tool/call` `{peer, session_id, context_id,
  turn_id, call_id, tool_call_id, args_digest, name, app, caller: {peer,
  session_id, context_id}, args, risk, confirm_required, timeout_ms,
  tools_version}` (`app` = the tool's owning app, which a cross-app tool
  names in its declaration; `caller` = `{kind, peer, session_id,
  context_id, turn_id}`, the calling peer, session and turn); `peer/tool/cancel`
  `{call_id, reason}` stops one, after which the host must not execute it.
  `generic_tools`, when given, is the peer's kernel tool set exactly (no
  kernel-side exclusions; it never adds a tool the session lacks). Approvals of these calls, and `turn/steer` / `turn/interrupt` on
  the peer's sessions, belong to the host connection: other connections do
  not see those approvals and are refused (`peer_host_connection_only`). Kernel approvals of these calls are once-only: no
  remembered scope answers them or is recorded from them. Destructive and outward tools need an `approval/requested` →
  `approval/respond` on the calling session first (the host renders it),
  except `confirm: app` tools, which the host hands to the owning app's own
  sheet for callers of every kind (`confirm_required: true`). Typed `data.kind`:
  `peer_not_host_bound`, `peer_tools_invalid`, `peer_tools_version_conflict`)
- `peer/tool/result` (accepted `UPCR-2026-035`: the host answers one
  `peer/tool/call`; `{session_id, peer?, host_token, call_id, ok?, data?,
  error?, status?: "awaiting_confirmation"}` → `{call_id, accepted,
  result_too_large?, awaiting_confirmation?}`; an acknowledgement extends a
  gated call's wait to the approval TTL; an unanswered non-read call ends as
  `outcome_unknown`; typed `data.kind` `peer_tool_call_not_found` for a
  finished, timed-out or cancelled call, whose late result is audited)
- `peer/purge` (accepted `UPCR-2026-034` amendment, #2604: the host erases
  a host-owned app peer. `{session_id, peer, host_token, profile_id?}` →
  `{session_id, profile_id, slug, name, purged, already_purged, purged_at,
  was_open, contexts, contexts_closed, interrupted, host_calls_failed,
  prompts_cancelled, erased, errors}`; closes an open peer first, fails its
  in-flight host tool calls (`peer_purged`), stops its and its contexts'
  running turns, then erases their transcripts, the memory namespace, the
  blackboard and a kernel-provisioned workspace, and frees the (app,
  account) binding; a failed erase entry finalizes nothing — the purge
  fails `peer_purge_incomplete` with the entries in `data.errors`, the peer
  stays closed and staged, and a retry runs the whole idempotent erase
  again; a retry after completion answers `already_purged`;
  host connection only; typed `data.kind` `peer_purge_not_owner`,
  `peer_purge_busy`, `peer_purge_in_progress`, `peer_purge_incomplete`,
  `peer_not_host_bound`)
- `peer/input/reject` (accepted `UPCR-2026-035`, #2618: the host refuses a
  `peer/input`; `{session_id, peer, host_token, input_id, reason:
  "signed_out" | "no_consent" | "busy" | "other", message?}` → `{input_id,
  rejected, reported_to: "call" | "system_session"}`; only from the connection
  the input was sent to, once, before a `turn/start` with its `turn_id`; the
  system agent's waiting `peer_send_input` fails with `peer_input_rejected:
  <reason>`, or the refusal is reported on the system session's next turn;
  the `turn_id` is released and a later `turn/start` with it is refused;
  typed `data.kind` `peer_input_reject_invalid`, `peer_input_not_found`,
  `peer_input_wrong_connection`, `peer_input_already_rejected`,
  `peer_input_already_started`)
- `session/tool_list/set` (accepted `UPCR-2026-035`, #2605: the host sets
  the durable, exact kernel tool list of one of its own sessions;
  `{session_id, host_token?, profile_id?, generic_tools: [string] | null,
  if_version?}` → `{session_id, profile_id, version, previous_version,
  generic_tools, applies: "next_turn"}`; `null` clears; it narrows every turn
  on the session in the serve and gateway paths, survives reconnects and
  restarts, never widens the profile policy, and an unreadable list keeps no
  tools; never from an external client; the host's own connection (`serve --stdio`, or
  a host-managed host-token connection), elsewhere the host token of an app peer the session prepared;
  typed `data.kind` `session_tool_list_invalid`,
  `session_tool_list_version_conflict`, `peer_host_token_mismatch`,
  `external_method_denied`)
- `session/tool_list/get` (accepted `UPCR-2026-035`, #2605: the host reads
  that list back; `{session_id, host_token?, profile_id?}` → `{session_id,
  profile_id, version, status: "none" | "set" | "cleared" | "unreadable",
  generic_tools}`; same authorization)
- `peer/tools/unregister` (accepted `UPCR-2026-035`: the host releases a
  host-owned app peer it no longer serves while its connection stays open;
  `{session_id, peer, host_token, profile_id?}` → `{slug, profile_id,
  unregistered}`; drops the peer's route and ends its calls in flight
  `host_gone`, so the system agent's later `peer_send_input` fails "not
  connected"; idempotent; `peer/tools/register` restores the route; refused
  to external clients)
- `server/instance.get` (shared local server identity; returns no credential;
  see [workspace teams ADR](https://github.com/octos-org/octos/blob/release/v2/docs/adr/automatic-workspace-peer-teams.md)).
- `peer/team/list`, `peer/team/leader/set`, `peer/team/message` (automatic
  workspace teams; capability `peer.workspace_team.v1`; contract below).
- `peer/gather` (#1801 v2 blackboard read: per staged peer its brief + the
  latest `result.md` — written server-side on every peer-session turn
  terminal — with per-field truncation flags and `result_updated_unix`;
  optional `slugs` filter; reading a stored profile does not bootstrap a
  runtime. Once bootstrapped, peer staging, results and parent continuation
  use the same active profile runtime as `session/open` and `turn/start`.)
- `profile/skills/list`, `profile/skills/registry/search`,
  `profile/skills/install`, `profile/skills/remove` (server-handled skills
  management). Installed list rows may include a package-local plain-text
  `description` (up to 1,024 UTF-8 bytes), omitted when unavailable.
  See [UPCR-2026-R54FDFF12](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R54FDFF12_INSTALLED_SKILL_DESCRIPTION.md)
  for source precedence, account/version binding, and compatibility.
- `profile/skills/install_reviewed` (gate `profile.skills.reviewed_install.v1`,
  accepted `UPCR-2026-R48CB467B`; strict opt-in review-bound install: params
  `{profile_id?, package, repo, source_commit, reviewed_at, platform,
  artifact?: {sha256, signature}, force?}` carry the EXACT reviewed identity —
  full 40-hex commit and per-platform 64-hex artifact digest + signature from
  the `profile/skills/registry/search` provenance projection
  (`source_commit`, `reviewed_at`, `binaries`), whose top-level
  `server_platform` (accepted UPCR-2026-R79767D0C) reports the Core host
  `{os}-{arch}` from the same `platform_key()` the install gate validates —
  so the client never guesses the platform from the browser — and the server re-checks them
  against the current registry and the downloaded bytes before any disk
  publish; result `{profile_id, ok, installed, package, repo, source_commit,
  reviewed_at, platform, artifact_sha256, artifact_bytes}` reports the actual
  object, as do `profile/skills/list` entries (`source_commit`,
  `reviewed_at`, `artifact_sha256`). Branch drift, registry entry swap,
  digest/signature/platform mismatch all fail closed with typed
  `data.kind` (`reviewed_install_invalid_params`,
  `reviewed_install_registry_mismatch`,
  `reviewed_install_verification_failed`,
  `reviewed_install_fetch_failed`,
  `reviewed_install_platform_unavailable`,
  `reviewed_install_already_installed`,
  `reviewed_install_unsupported_layout`, `reviewed_install_unsafe_tree`,
  `reviewed_install_publish_failed`,
  `reviewed_install_rebuild_failed`). Synchronous one-shot: no replay, no
  branch following on update)
- `skill/action/list`, `skill/action/invoke` (gate `skill.actions.v1`,
  accepted `UPCR-2026-044`; manifest-declared skill actions only)
- `skill/action/job/list`, `skill/action/job/read`, `skill/action/job/dismiss`, `skill/action/job/retry` (gate
  `skill.action_jobs.v1`, accepted `UPCR-2026-045`; persisted background skill
  action jobs only)
- `mcp/status/list`, `tool/status/list` (accepted `UPCR-2026-017`)
- `mcp/connector/create`, `mcp/connector/update`, `mcp/connector/delete`,
  `mcp/connector/set_enabled`, `mcp/connector/reconnect`, `mcp/connector/test`
  (gate `mcp.connector.manage.v1`, UPCR-2026-062)
- `mcp/chat/set_access`, `mcp/chat/forget_tool` (negotiated `mcp.chat_consent.v1` and `approval.typed.v1`)
- `mcp/oauth/start`, `mcp/oauth/complete`, `mcp/oauth/cancel`, `mcp/oauth/revoke`
  (gate `mcp.oauth.v1`, UPCR-2026-062)
- `team/owner/set`, `team/workspace/create`, `team/workspace/list`,
  `team/invitation/create`, `team/invitation/preview`, `team/invitation/accept`,
  `team/invitation/revoke`, `team/invitation/resend`, `team/roster/get`,
  `team/member/seat/set`, `team/member/remove`, `team/workspace/files/list`,
  `team/workspace/files/search`, `team/workspace/file/read`,
  `team/workspace/file/write`, `team/workspace/preview/sign`
  (gates `team.workspaces.v1` and `team.conditional-writes.v1`, `UPCR-2026-N175`)
- `onboarding/local_models` (accepted UPCR-2026-R86FDE405) takes `{}`.
  An unscoped, authenticated administrator WebSocket on a local solo server with
  profile and user stores can call it before or after creating a profile.
  Profile-routed, ingress and host-managed connections and stdio omit the method.
  The same authorization applies at dispatch, before opening a socket.
  The result is `{services: [{service, status, models: [{id, vision, tools}]}]}`.
  Each of `ollama` and `lm_studio` independently returns `available` (possibly
  empty), `unreachable`, `authentication_required` or `invalid_response`.
  Failed rows have no models. An undeclared capability is null.
  Core uses numeric loopback only, bypasses proxies, refuses redirects and does
  not load a model or read or write profile configuration. Ollama uses
  `11434/api/tags` and, when needed, `11434/api/show` for local completion models.
  LM Studio uses `1234/api/v1/models` for chat model metadata. Its REST list
  also includes linked devices, so Core verifies local model keys using the SDK
  `listDownloadedModels` call on `1234/system`. Only an explicit null
  `deviceIdentifier` identifies a local download. Keys shared with a linked
  device are omitted. A failed verification returns a service failure.
  Limits are 2 seconds per HTTP request or SDK exchange, 8 seconds per service,
  1 MiB per HTTP body or SDK message and 64 entries per inventory. An oversized
  inventory is invalid. Neither service returns private paths or raw metadata.
  [LM Studio REST list](https://lmstudio.ai/docs/developer/rest/list) ·
  [SDK model provenance](https://github.com/lmstudio-ai/lmstudio-js/blob/main/packages/lms-shared-types/src/ModelInfoBase.ts)
- `onboarding/workspace_probe` (gate `onboarding.workspace_probe.v1`,
  local-solo only; #1057)
- `onboarding/workspace_list`, `onboarding/workspace_create` (gate
  `onboarding.workspace_browse.v1`, local-solo only;
  WEB-WORKSPACE-BROWSER-CONTRACT-5000. Server-side folder browsing for the
  workspace-creation form: `workspace_list` answers
  `{canonical_path, parent_path, writable, entries[{name, path, writable}],
  truncated, hidden_skipped}` for a resolved directory — directories only,
  sorted case-insensitively, dot-directories counted in `hidden_skipped`,
  at most 500 entries with `truncated` set when more existed, `parent_path`
  null at the filesystem root or when the parent would be a banned system
  path; `workspace_create` takes `{parent, name}` and answers
  `{canonical_path, created}`, with `created: false` for an existing
  directory of that name — an idempotent success, not an error. Typed
  `data.kind` errors, same shape as the probe:
  `workspace_list_invalid_path`, `workspace_list_not_found`,
  `workspace_list_not_a_directory`, `workspace_list_permission_denied`,
  `workspace_list_root_escape` (with `banned_root`),
  `workspace_create_invalid_name`, `workspace_create_parent_not_found`,
  `workspace_create_parent_not_a_directory`,
  `workspace_create_permission_denied`, `workspace_create_root_escape`,
  `workspace_create_exists_not_directory`, and `profile_local_unsupported`
  on tenant/cloud. A client that does not see the feature keeps the
  typed-path form and hides every browsing affordance — fail closed.)

Notifications:

Session (server-pushed open-state echo for reconnect/replay):

Notification redaction (feature `notifications.secret_redaction.v1`, accepted
`UPCR-2026-070`): the server ALWAYS scrubs known secret shapes (API keys,
tokens, private-key blocks) from the secret-bearing FIELDS of every
notification it emits — live frames and ledger replay/hydrate alike —
replacing them with the redaction marker. The scrubbed surface today is:
`tool_started.arguments`, `tool_completed.output_preview`,
`approval/requested` (title, body and the typed command line + argv),
`approval/decided` (client note, scope), and the v2 envelope
`tool_start`/`tool_end` previews. Streaming message text
(`MessageDelta`) and the remaining notification payloads are NOT scrubbed:
model output is not a credential carrier the server can police, so a client
that renders notification text directly must still treat it as
potentially sensitive. The behaviour is unconditional — unnegotiated and
negotiated clients receive identically scrubbed payloads and there is no
opt-out.

- `session/open` (same method name as the §7 command; emitted as
  `UiNotification::SessionOpened` and replayed from the durable ledger)

Turn, message, and tool lifecycle (raw source records are projected as v2; §14):

- `turn/started`, `turn/completed`, `turn/error`
- `turn/steer_applied` (slim server, advertised in `supported_notifications`)
  carries `{session_id, turn_id, text}` in the standard event envelope, with
  `text` in `payload`. It records the point at which the loop appends the
  accepted text as a user message for its next model call. The earlier
  `steered: true` response only confirms admission. Each application retains
  the same turn id and starts a new text segment. Full projection clients
  receive the existing `user_message` envelope instead.
- `turn/steer_dropped` (accepted `UPCR-2026-033`) — returned unconsumed steer
  inputs, emitted at turn end after the turn can no longer accept steers and
  BEFORE its terminal frame. `params` carry the `session_id`, `turn_id`,
  optional `topic`, the still-pending steer `inputs` in buffer order, and a
  `reason` (`interrupted` | `turn_ended`), so the client can re-queue them
  deterministically. Delivery is unfiltered; the negotiated
  `event.turn_steer_dropped.v1` feature licenses a client to treat a
  terminal without a preceding `turn/steer_dropped` naming its steer as
  consumed by the server.
- `message/delta`
- `message/reasoning_delta` (live LLM reasoning/thinking stream, sibling of
  `message/delta`; #1502)
- `message/persisted` (retired historical notification, `UPCR-2026-012`)
- `turn/spawn_complete` (historical source for v2 `background/spawn_complete`)
- `tool/started`, `tool/progress`, `tool/completed`

Approval lifecycle:

- `approval/requested`, `approval/auto_resolved`, `approval/decided`,
  `approval/cancelled`

Structured user-question lifecycle (gate `user_question.v1`, proposed
`UPCR-2026-023`):

- `user_question/requested`
- `user_question/cancelled` (UPCR-2026-055)

Skill action jobs (gate `skill.action_jobs.v1`, accepted `UPCR-2026-045`):

- `skill/action/job/updated`

Task and progress:

- `task/updated`
- `plan/updated` (gate `plan.todos.v1`; model-authored plan/todo checklist
  snapshot that replaces any prior plan wholesale; #1622)
- `task/output/delta`
- `progress/updated`
- `warning`
- `protocol/replay_lossy`

Projection and session bridging (accepted `UPCR-2026-014`):

- `projection/envelope` — wire `params` carries the bare `EnvelopeV2`
  fields FLATTENED with the routing keys `session_id` (preserved session key) +
  optional `topic`, so a multi-session client can route each envelope
  (`feat(envelope-wire-routing)`); see § 14.1.
- `file/attached`
- `session/event`

Voice rich-output visual lifecycle (#1477, ungated; accepted
`UPCR-2026-024`):

- `visual/generating`, `visual/succeeded`, `visual/failed` — typed
  lifecycle for a background visual artifact (illustrated HTML / image /
  infographic) produced by a voice turn. Emitted on the same
  ledger-backed live path as `file/attached`, but kept distinct from it:
  `file/attached` stays a pure artifact-delivery signal while these carry
  the placeholder lifecycle. Artifact delivery uses the canonical v2
  `file_attached` payload. See § 8.

Voice reply-audio streaming (gate `event.voice_audio.v1`; #1504):

- `voice/audio_chunk` — streamed reply-audio frames (base64) for a voice turn.
  Delivery is gated by the `event.voice_audio.v1` capability: a client that did
  not negotiate it is filtered off the chunk stream and instead receives the
  whole-file audio as a canonical v2 `file_attached` payload when the
  artifact is produced. That canonical payload does not require the
  historical `event.file_attached.v1` token.

Voice exit intent (ungated; accepted `UPCR-2026-025`):

- `voice/exit` — the voice turn detected an end / goodbye / mute intent
  (the model appended an in-band `[[EXIT]]` control marker, which the
  backend strips from every model-/client-facing surface). The client
  leaves the `/voice` screen and returns home — after the turn's farewell
  audio finishes playing (navigation is gated client-side on the reply
  audio draining). Emitted on the same ledger-backed live path as
  `file/attached`. See § 8.

Router and queue (Wave4-A):

- `router/status`, `router/failover`, `queue/state`

M15 agent/goal/loop autonomy (accepted `UPCR-2026-021`):

- `agent/updated`, `agent/output/delta`, `agent/artifact/updated`
- `session/goal/updated`, `session/goal/cleared`
- `loop/updated`, `loop/fired`
- `monitor/updated`, `monitor/fired`, `monitor/expired`

On a connection pinned to an authenticated profile scope, durable
`agent/updated` frames are delivered (live and on reconnect replay) only
when the stamped `agent.profile_id` equals that scope; unscoped (admin /
routed-header) and stdio connections receive every profile's frames
(`UPCR-2026-R8C3A1D2E`).

M16 context lifecycle (gate `context.lifecycle.v1`):

- `context/compaction_completed`, `context/compaction_started`, `context/normalization_reported`
- `context/state_reported` (additionally gated on `context.state.v1`: live token estimate mid-turn)

Session orchestration status (whole-job indicator; ungated; accepted
`UPCR-2026-033`):

- `session/orchestration` — per-connection indicator snapshot for each open
  session: `active:true` with `running_agents`, `pending_continuations`, and
  an optional coarse `phase` while a turn, a non-terminal sub-agent, or a
  queued master continuation is in flight, then one final `active:false`
  when the session drops out. Emissions are deduped to changes, so a session
  stays active across the sub-agent-complete → master-re-entry gap.

Peer staging (#1801 v3, ungated):

- `peer/team/updated` — ephemeral complete team snapshot for a connection
  that called `peer/team/list` or `peer/team/leader/set`; re-list after reconnect.
- `peer/team/message_received` (gate `peer.team_message_record.v1`, proposed
  `UPCR-2026-RF506E103`) — durable record of a workspace peer message
  delivered to this session; contract in the workspace teams section below.
- `peer/staged` — agent-initiated peer staging: the model's `peer_handoff`
  tool staged a sovereign peer session server-side (durable brief + optional
  fenced worktree), and the client auto-opens the staged session (topic
  `peer-<slug>`) in the background. `params` carry the ORIGINATING
  `session_id` plus `topic`, `slug`, `brief`, `brief_path`, `cwd`,
  `worktree_branch?`, and `profile_id` — the same facts a `peer/prepare`
  result entry carries. Durable: reconnect replay redelivers it, so clients
  dedup by existing session for the topic. On a connection pinned to an
  authenticated profile scope the frame is delivered only when its
  `profile_id` equals that scope; unscoped and stdio connections receive
  every profile's frames (`UPCR-2026-R8C3A1D2E`).
- `peer/closed` — agent-initiated peer teardown: the model's `peer_close`
  tool retired a staged peer (durable brief and optional fenced worktree
  evicted), so the client tears down the peer pane it opened (topic
  `peer-<slug>`). `params` carry the ORIGINATING `session_id` plus `topic`,
  `slug`, and `profile_id`. Durable: reconnect replay redelivers it, so
  clients dedup by the already-closed peer for the topic. The same
  profile-scoped delivery rule as `peer/staged` applies
  (`UPCR-2026-R8C3A1D2E`).

Host-registered peer tools (UPCR-2026-035; sent only to the connection that
registered a host-owned app peer's tools with `peer/tools/register`):

- `peer/tool/call` — run one app tool: `{peer, session_id, context_id,
  turn_id, call_id, tool_call_id, args_digest, name, app, caller, args,
  risk, confirm_required, timeout_ms, tools_version}`. Approvals of these
  calls carry `approval_kind: "host_tool"` and `typed_details.host_tool`
  `{app, tool, args, risk, outward, calling_peer?, calling_session_id,
  context_id?, tool_call_id?, outcome_unknown_before}` for the host's own
  sheet. The host answers with `peer/tool/result`.
  Ephemeral: never replayed; a host that is gone fails the call.
- `peer/tool/cancel` — the kernel stopped waiting for `call_id`
  (`reason`: `timeout` | `cancelled`).
- `peer/input` — the system agent's `peer_send_input` to a host-owned peer:
  `{peer, session_id, input_id, turn_id, text}`. The host starts the peer's
  turn itself (`turn/start` on `session_id` with `turn_id` and the text, on
  the same connection), or refuses it with `peer/input/reject`. Never run as
  a kernel-internal turn; with no host connected `peer_send_input` fails and
  nothing is queued. Ephemeral. The kernel labels that turn `system_agent`
  (a different `turn/start` `origin` is refused). The person's own turns
  run in parallel in a request context opened with `share_history`
  (UPCR-2026-034, amended 2026-09-29), each lane shown the other's recent
  turns read-only.

Background activity — the human sink (#2019, gate `event.background_activity.v1`):

- `background/activity` — one background event that woke the model, surfaced
  to the HUMAN. Monitor event lines (#1977) and claimed fleet outbox events
  already exist, are already durable, and already have producers; their only
  consumer is the model, so a monitor that fires forty times during a loop is
  invisible to the user. `params` carry the REQUIRED `session_id` of the
  session that owns the emitter (the routing key), `origin_kind`
  (`monitor` | `fleet`), `origin_id`, optional `origin_label`, the observed
  `text`, `emitted_at_ms`, plus `dropped_count?` / `suppressed` for the
  per-origin cap's visible drop marker. Durable: a client disconnected
  mid-loop replays the stream by cursor rather than losing its middle.
  Purely additive — the model is woken exactly as before, and this stream is
  never routed back into model context.

### Durable background runs

[UPCR-2026-R94F8B0DC](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R94F8B0DC_DURABLE_BACKGROUND_RUNS.md) defines `task/run/list`, `task/run/read`, and `task/run/resume`. Authenticated WebSocket clients explicitly negotiate both `workspace.session_refs.v1` and `task.background_runs.v1`. A run is addressed by its original `session_ref` and independent `run_id`; each supervised attempt has a separate task ID. A resume request commits its expected revision and caller-scoped request ID with the attempt reservation. A replay returns the original acceptance snapshot.

A trusted single-invocation background skill action opts in with `checkpoint_version` in its manifest. Its existing `skill/action/invoke` response includes the initial snapshot in `run`. Core passes the validated action `arguments`, `run_id`, and the private `checkpoint` (initially null) to the bound tool. A tool can return `{"state":"recoverable","checkpoint":…}` or `{"state":"succeeded","outputs":[…]}`. Each output supplies a stable `logical_output_key`, workspace `source`, and `display_name`. Stored copies use the session-authorized download route.

## 7. Command Semantics

### `session/open`

Purpose:

- open a session for interactive control
- declare the client’s current `after` cursor for resume/replay

Minimum params:

- `session_id`
- optional `profile_id`
- optional `cwd`
  Capability-gated per-session workspace request from accepted
  `UPCR-2026-003`. Clients may send it only when requesting
  `session.workspace_cwd.v1`. The server must canonicalize and approve it
  against runtime filesystem roots before binding cwd-scoped tools.
- optional `after`
- optional `client_commands`
  Slash commands the client handles itself, from accepted `UPCR-2026-037`
  (leading `/` optional). The server lists the accepted names in the session's
  system prompt. The declaration is per-open, not sticky: every `session/open`
  replaces the session's previous one, omitting the field declares none, and
  the server clears it when the declaring connection closes. Across concurrent
  connections the last open wins. Names are filtered server-side: at most 32
  characters of ASCII alphanumerics, `-` and `_`, deduplicated, first 64 kept,
  and the gateway server-state commands (`/adaptive`, `/router`, `/queue`,
  `/reset`) dropped. The names that survive are echoed in the result's
  `accepted_client_commands`.
- optional `work_mode` (`"chat" | "code"`, `UPCR-2026-R6982BEFC`)
  Requires `session.work_mode.v1`. The open that creates the session records
  it; a session created without one is Code. Opening an existing session with
  a different mode fails with `invalid_params`, `data.kind =
  "work_mode_mismatch"`: a session's mode never changes. `session/create`
  accepts the same field.
- chat folders (`UPCR-2026-R1EFC56A3`, ungated): a chat made by
  `session/chat/create` opens only in its own folder. Without `cwd` it opens
  there; any other `cwd` fails with `invalid_params`, `data.kind =
  "chat_workspace_mismatch"` and `data.workspace_root`. Any other session whose
  `cwd` is a chat folder, is below one, or is the profile data directory or
  its `chats` folder fails with
  `permission_denied`,
  `data.kind = "chat_workspace_reserved"`. A chat whose folder is missing or
  is not a real directory fails with `permission_denied`, `data.kind =
  "chat_workspace_unavailable"`.

Expected result:

- active session metadata
- accepted cursor baseline if relevant
- optional `workspace_root` when the server has accepted or already knows the
  session workspace

Optional result fields from accepted `UPCR-2026-002`:

- `panes`
  Capability-gated workspace, artifact, and git pane snapshot payload. Servers
  may include it only when `pane.snapshots.v1` is negotiated. Clients must keep
  fallback pane rendering when it is absent.

Optional result fields from accepted `UPCR-2026-003`:

- `workspace_root`
  Canonical server-approved workspace root for the session. Clients should use
  it for display/status and must not infer approval from the requested `cwd`
  alone.

Required result fields from accepted `UPCR-2026-007`:

- `capabilities`
  Negotiated `UiProtocolCapabilities` payload. Always present. Carries the
  protocol version, capability schema version, server-advertised method and
  notification sets, and the `supported_features` subset honoured for this
  session. When the client did not send `X-Octos-Ui-Features`, the field
  echoes the server's first-server-slice default so a discovery-aware client
  can still learn the surface in-band. When the client sent feature tokens,
  `supported_features` is the intersection of the request with the server's
  known feature registry — the server never advertises a flag the client did
  not request. Capability-gated methods (`task/list`, `task/cancel`,
  `task/restart_from_node` behind `harness.task_control.v1`) appear in
  `supported_methods` only when their gating feature is in the negotiated
  `supported_features`, so the advertised method set always agrees with the
  callable surface.

Optional result fields from the M16 `context.lifecycle.v1` contract:

- `context`
  Server-owned lifecycle envelope for the opened session. Present when
  `context.lifecycle.v1` is available for the connection. It contains
  `schema = "octos.context.lifecycle.v1"`, the same `context_state` under
  `state`, and compaction metadata including count and the latest compaction
  record.
- `context_state`
  Server-owned model-visible context state for the opened session. Present
  when `context.lifecycle.v1` is available for the connection. It uses the
  `UiContextState` shape documented under `session/status/read` and is sourced
  from the same canonical profile/session store used by `turn/start` and
  `session/hydrate`.

Optional result fields from accepted `UPCR-2026-038`:

- `accepted_client_commands`
  The names the server accepted from this open's `client_commands`, each as
  `/name`, in declaration order. Present whenever the request carried
  `client_commands` and the server applied it, including as `[]` when every
  name was dropped. Absent when the request omitted `client_commands`.
  Ungated.

Optional result fields from `UPCR-2026-R6982BEFC`:

- `work_mode`
  The session's durable mode, `"chat"` or `"code"`. Present exactly when the
  connection negotiated `session.work_mode.v1`; only the opening connection's
  reply carries it. `session/hydrate` results carry it under the same rule.

### `session/history/list`

This raw AppUI method is advertised in `supported_methods`. Params are
`{ workspaces?: string[], profile_id?: string, offset?: number, limit?: number }`.
It lists profile stores and known project stores, respecting the connection's
frozen profile scope. Admin/unscoped connections may list all profiles;
session-ingress credentials cannot call it. Up to 128 workspace hints are
accepted; paths pass the same canonicalization and workspace gate as `session/list`.
Internal child transcripts and host-bound app peer/context history are excluded.

The result is `{ sessions, total, next_offset, workspaces,
unavailable_workspaces, coverage: "profile_and_known_workspaces" }`.
`limit` is 1..200, default 100. Rows carry the usual session metadata plus full
`id`, `profile_id`, and `workspace_root` (null for a profile store). Clients key
rows by all three fields and reopen with that exact profile/workspace, using a
fresh history/replay authority when one wire id occurs in different stores.

Project addresses are remembered under the owning profile's data directory
when a project session opens. A validated hint naming an existing session
store is also remembered. This index survives server restarts and is shared by
local terminal/server processes using that profile; it holds no transcripts
and grants no permission. Each saved path is revalidated before listing.
Missing projects are reported in `unavailable_workspaces`, never recreated.
The catalog does not recursively scan the filesystem. Older projects can be
included by adding their workspace once. Runtime startup does not register
app-owned or ephemeral stores as project history.

### `session/history/search`

An optional raw AppUI read for one profile and one negotiated catalog.
Send `{profile_id, scope, query, limit?, cursor?}`. Use
`{work_mode:"code", cwd}` for a cwd-scoped Code store or `{work_mode:"chat"}`
for the profile's Chat catalog. The trimmed literal query accepts 1–256 UTF-8
bytes and matches case-insensitively. The limit defaults to 25 and clamps to 1–50.
See the [request and result example](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R0181EB25_SCOPED_SESSION_TEXT_SEARCH.md).

The first page fixes the candidate order by descending catalog update time,
then ascending full session ID. Later additions are outside this search.
Each page rechecks the profile, workspace and current candidate membership
and searches the then-visible, rollback-folded history. A title match wins over
the newest matching user or assistant message. Results include the full
`(profile_id, workspace_root, id)`, `work_mode`, nullable title, `matched`
and a plain-text excerpt of at most 240 UTF-8 bytes.

Follow `next_cursor` even when `matches` is empty. Opaque, single-use
continuations are bound to the connection, profile, canonical scope and query.
The connection retains its eight newest unfinished searches. Invalid or
expired cursors require a new search. A scope denial returns an error.
When a storage or resource bound prevents complete coverage, `incomplete`
stays true through the final page. Each page inspects at most 32 candidate
transcripts, each up to 16 MiB across both layouts. Discovery inspects
at most 8192 directory entries and retains up to 1 MiB of candidate identity text. Session-ingress and host-managed external
connections cannot search. Clients without this method may filter catalog
titles and last-prompt previews.

### `session/hydrate`

Purpose:

- return the authoritative chat-state projection for a session
- hydrate messages, threads, turns, pending approvals, and replay envelopes
  according to the request's `include` filter

Gate:

- `state.session_hydrate.v1`

Minimum params:

- `session_id`
- optional `session_ref` from a successful open on this connection. Include it on every page when two open workspaces share the same `session_id`. A bare ID then returns `ambiguous_session`.
- optional `include`
- optional `after`
- optional `message_cursor` returned by Core for a bounded body read (UPCR-2026-R69DCBC9B)

On frame overflow the latest selected turn is returned as complete message rows.
Older whole rows may be omitted. The existing message omission marker carries
a `message_cursor` for the missing range. If the latest turn itself cannot fit,
error `-32005` has `data.kind = "hydrate_message_content_required"`,
`truncated: true`, `method: "session/hydrate"` and a `message_cursor` for that turn.

To read those bodies, send `{session_id, message_cursor}` with no filters.
Each result has `session_id`, the original ledger `cursor`, and `message_chunk`
with row `seq`, UTF-8 byte `offset`, exact `content` (up to 64 KiB), and `next`.
At offset zero, use all the chunk's row fields as the ordinary negotiated
`HydratedMessage` projection. On later pieces append only the body. Follow
`next` until null. If the row's metadata alone cannot fit with a first piece,
Core returns `hydrate_references_unavailable` with reason `response_bytes_limit`.
Treat the cursor as opaque. A missing or replaced range end returns
`stale_message_cursor`; restart hydration. The anchor checks the ending row's
position and persistence timestamp. Chunk reads do not advance live replay.
On overflow the canonical, background, and tool replay arrays and the thread
checkpoints are withdrawn together. Thread and turn omission markers report
counts and positions without a continuation cursor.

For a conversation export, request `include: ["complete_messages"]` without
`after` (UPCR-2026-R2B71E5ED). The `messages` result then includes the
session's visible sealed history. A server that does not recognize this
selection omits `messages`. A recognized selection returns an array, including
an empty array for an empty session, or a read error. If the encoded complete response exceeds the transport frame limit, Core returns `FRAME_TOO_LARGE` (-32005) with `data.limit_bytes` and no partial result.

Optional result fields from the M16 `context.lifecycle.v1` contract:

- `context`
  Full lifecycle envelope for the hydrated session, using the same shape as
  `session/open`.
- `context_state`
  Typed model-visible context state for the hydrated session. This state must
  be read from the same canonical profile/session store used by `turn/start`,
  not reconstructed by the client from hydrated chat rows.

Optional `messages` row fields from accepted `UPCR-2026-039` (ungated; the
rows of `session/rollback`'s `thread` carry them too):

- `tool_call_id`
  On a tool-result row (`role: "tool"`), the id of the assistant tool call it
  answers.
- `tool_name`
  On a tool-result row, the name of the tool that call ran (the `tool_name` of
  `tool/started`), from the nearest earlier row whose `tool_calls` hold the
  id, looked up in the whole transcript whatever `after` is. Absent when the
  transcript lacks that call.
- `tool_calls`
  On an assistant row that called tools, `{tool_call_id, tool_name}` per call,
  in call order, without the arguments. Omitted when the row made no call.

Optional `is_error` row field from accepted `UPCR-2026-086` (ungated; on the
`messages` rows of `session/hydrate`): on a tool-result row, the outcome of
its `tool_call_id` from the retained `tool/completed` notification — `true`
for `success: false`, `false` otherwise. Derived server-side from the
canonical ledger, never from the row text; absent when the transcript holds
no completion for the call ("unknown") and on every non-tool row.

Optional `file_mutations` (UPCR-2026-069, advertised as
`state.session_file_mutations.v1`, additive and ungated): an oldest-first
array of existing `UiFileMutationNotice` values (`path`, `operation`, optional
`preview_id`, `tool_call_id`, `bytes_written`). Included with the `messages`
section; omitted otherwise. It is a snapshot of actual mutations in retained
ledger history through the result cursor, independent of `after` and the hot
ring. Clients replace their session change list from this snapshot, then apply
live notifications after the cursor. Old servers omit it; absence must not
clear existing live observations. Preview IDs are fetched with
`diff/preview/get`; no proposal or current workspace diff is synthesized.
Existing session/profile/workspace authorization and ledger retention apply.
Conversation rollback does not undo files and omits this optional snapshot.

Turn lifecycle timestamps follow UPCR-2026-078. `started_at` comes from the
turn-started event. `completed_at` comes from the durable ledger `recorded_at`
captured when the terminal event was appended, and is identical across full and
turn-scoped projection, repeated hydrate/state reads, and cold recovery. The
optional `completed_at_durable` is `true` only when that projection actually
read `completed_at` from an original execution terminal's durable `recorded_at`.
A recovery-synthesized `orphaned_by_restart` terminal retains its recovery
`completed_at` for compatibility but omits the boolean on first and repeated
cold recovery. Active turns, including reused turn ids, omit both fields;
legacy terminal records without `recorded_at` and older cores omit the boolean.
Clients may display elapsed time only when it is `true` and start/end are valid. The projection
never substitutes the snapshot time or a message persistence time.

This authoritative replacement is complete-or-error: storage/record failures
and budget exhaustion fail the whole hydrate RPC, with no partial result.
Retained-reference scans are limited to 32 files / 64 MiB read and 8 MiB selected
reference JSON; mutations are limited to 1,024 notices / 256 KiB serialized JSON.
Identity and mutation references share one scan on the blocking pool. Conversation
previews omit whole records and may withdraw canonical replay together with its
checkpoints. The complete response, including mutations, fits the 1 MiB limit. Mutations are
never truncated; if the combined result still cannot fit, the whole RPC fails. `INTERNAL_ERROR` includes
`data.kind = "hydrate_references_unavailable"`, `reason`, `limit`, and `retryable`
as specified in UPCR-2026-069. Clients should retain their prior view and surface
the error, but this server behavior does not establish that clients implement
error-state preservation. A limit failure does not promise success on identical
retry; the mutation count and byte limits alone do not guarantee frame fit.
Mutation references remain unpaginated. Lazy recovery repairs only the
latest unterminated tail. Malformed records remain errors, and a confirmed
malformed-history latch cannot be bypassed by same-process tail repair. Read-only
I/O failures, including directory/index and dangling-log errors, are explicitly
retryable after storage repair. A successful recovery restores complete durable
references and original `recorded_at` values, reconciles crashed lifecycle rows,
and then admits new work.

Durable/ambiguous append failures follow the write-ahead contract: no success ACK,
ring/live publication, cursor advancement, or terminal completion. A partial write
attempts rollback under the writer lock, but even successful rollback does not
clear the session's failure latch. Storage repair and idle/LRU eviction cannot
clear it either; restart reconciles actual durable history before allocating a
new cursor. Hydrate reports non-retryable `durability_failed` in this state. There
is no RAM-only success or failed-write reference cache. Existing snapshot caching,
retention, and page-cache durability policy remain unchanged.

### `turn/state/get`

Purpose:

- return deterministic lifecycle state for one turn using the active-turn
  registry plus the durable ledger projection
- return `state = "unknown"` rather than an error for a missing turn
- with `state = "unknown"`, return `running = false` when the server is certain
  it is not executing the turn (no registry entry, no ledger record, no
  admission in flight), so a client can stop holding for a turn lost across a
  restart ([UPCR-2026-031](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_031_TURN_STATE_NOT_RUNNING.md))

Gate:

- `state.turn_state_get.v1`

Minimum params:

- `session_id`
- `turn_id`

Turn-time result fields:

- `completed_at`: original execution terminal's durable `recorded_at` when available; omitted for active/interrupting turns, including reused turn ids, and for legacy terminal records without durable time. A recovery-synthesized `orphaned_by_restart` terminal retains its recovery timestamp for compatibility.
- `completed_at_durable`: `true` only when `completed_at` came from an original execution terminal's durable `recorded_at`; omitted for active/interrupting turns, legacy records, recovery-synthesized terminals, and older cores. Clients may display elapsed time only when it is `true` and start/end are valid.

Optional result fields from the M16 `context.lifecycle.v1` contract:

- `context`
  Full lifecycle envelope for the requested session at the time of the state
  read. During an active turn this must prefer any live prompt-time compacted
  context generation over a rebuild from durable user-facing rows.
- `context_state`
  Typed model-visible context state corresponding to `context.state`.

Optional additive live-activity snapshot fields on `turn_state` (`session/hydrate`, `session/status/read`, `turn/state/get`):

- `active_tools`: bounded array of in-flight/completed tool snapshots for the currently running turn (`tool_call_id`, `name`, optional `arguments_preview`, `latest_progress`, `output_preview`, `status`: `"running" | "complete" | "error"`, `started_at`), allowing clients reconnecting mid-turn to reconstruct live tool progress instead of appearing idle.
- `has_model_activity`: `true` once the active turn has emitted any reasoning delta, text delta, or tool call, so clients reconnecting mid-turn do not falsely display first-response wait prompts.

### `turn/start`

Purpose:

- start one user-visible turn on a session

Minimum params:

- `session_id`
- `turn_id`
- `input`

Optional params (among others):

- `origin` `{kind: "person" | "system_agent" | "app", label?}` — who speaks
  in this turn of a host-owned app peer's shared conversation
  (UPCR-2026-034, amended 2026-09-28). Only on the peer's own session
  `<originator base>#peer-<slug>` or on a request context opened with
  `share_history` (amended 2026-09-29: there `person` is the default and
  only `person` or `app` are accepted), only from the peer's host
  connection, and never `system_agent` (the kernel labels a turn started
  from its `peer/input` itself). The kernel prefixes the prompt with a stable marker
  (`[from the person]`, `[from the system agent: …]`) and records
  `origin:` in the peer's `result.md`. Typed `data.kind`:
  `turn_origin_not_allowed`, `turn_origin_host_only`,
  `turn_origin_mismatch`.

Behavior:

- server emits `turn/started`
- server emits canonical `projection/envelope` v2 payloads for assistant/tool
  output, alongside applicable `task/updated`, `warning`, and control events
- server finishes the foreground projection with `turn_terminal`; its outcome
  distinguishes completion, error, interruption, and rate limiting (§14)
- one turn per session: a start while a turn runs is refused with
  `data.kind: "turn_in_progress"`; the kernel does not queue

### `review/start`

Purpose:

- start the server-owned product code-review workflow for a session
- let the backend choose and supervise native/CLI/MCP specialist agents
- the server binds external review workers to the session permissions and tool
  list before dispatch. An adapter that cannot enforce these limits produces a
  failed specialist record before execution. Every review has a tool list, even
  for an unscoped full-access session. Raw CLI and built-in HTTP/stdio MCP
  reviewers cannot bind it. Native reviewers and permission-aware adapters can
  still participate.
- expose progress through the existing `turn/*`, `task/*`, and `agent/*`
  notification surfaces

Gate:

- `review.start.v1`

Minimum params:

- `session_id`
- optional `turn_id`; if omitted, the server assigns one
- optional `profile_id`, scoped by the same profile/session rules as
  `turn/start`
- optional `target`; accepted shapes include
  `{ "type": "uncommitted_changes" }`, `{ "type": "base_branch",
  "base_branch": "main" }`, `{ "type": "commit", "commit": "..." }`, and
  `{ "type": "custom", "path": "..." }`
- optional `prompt` or `instructions`
- optional `delivery`; current implementation supports inline chat delivery

Result:

```json
{
  "accepted": true,
  "session_id": "local:demo",
  "turn_id": "019e...",
  "workflow": "code_review",
  "backend": "native",
  "agent_count": 4
}
```

Behavior:

- server emits `turn/started`
- server emits `task/updated` and `task/output/delta` for the review swarm
- server resolves native specialists from server configuration, not from a
  hard-coded AppUI client contract. Resolution order is:
  `OCTOS_REVIEW_NATIVE_SPECIALISTS_JSON`, profile
  `review.native_specialists`, built-in default template. Optional CLI/MCP
  specialists are added when their backend configuration is available, so
  `agent_count` is dynamic.
- server emits `agent/updated`, `agent/output/delta`, and
  `agent/artifact/updated` for specialist lifecycle, output, and artifacts
- server mirrors supervised background tasks launched by the legacy
  `TaskSupervisor` path, including `spawn_only`, `run_pipeline`, and child
  session tasks, into the same `agent/updated` surface. Clients should treat
  `agent/list`, `agent/status/read`, `agent/output/read`, and
  `agent/artifact/*` as the unified supervision surface instead of special
  casing review specialists.
- server may emit intermediate `message/delta` when one specialist finishes
- server emits a final joined assistant answer, then `turn/completed`
- `turn/interrupt` against the returned `turn_id` cancels the workflow and
  terminally reports `turn/error` with `code = "interrupted"`

### `turn/interrupt`

Purpose:

- stop a running turn deterministically

Minimum params:

- `session_id`
- `turn_id`

Behavior:

- if the turn is still running, server stops it and emits terminal state
- if already completed, behavior should be idempotent and explicit

Minimum result fields:

- `interrupted` (`bool`)
  `true` iff the server stopped the turn (or the turn had already been
  interrupted). `false` iff the interrupt was declined or the turn was
  already in a non-`interrupted` terminal state.

Optional result fields from accepted `UPCR-2026-008`:

- `reason` (`string`)
  Non-terminal diagnostic explanation when `interrupted` is `false`. String
  registry; initial value: `turn_id_mismatch`. Future values must be
  registered via UPCR.
- `terminal_state` (`string`)
  Set when interrupt was sent against a turn that had already reached a
  terminal state. String registry; values: `completed`, `errored`,
  `interrupted`. Future values must be registered via UPCR.
- `ack_timeout` (`bool`)
  Set to `true` only when the server captured the interrupt and emitted the
  wire-side terminal event but could not confirm client receipt within the
  ack window. The interrupt itself is captured (`interrupted` is `true`);
  only client-side receipt is uncertain. Omitted otherwise.

The canonical minimal wire shape is preserved: when no diagnostic fields
apply, the result is `{ "interrupted": <bool> }`.

### `spend/limits/get` and `spend/limits/set`

An authenticated profile owner or administrator can discover both methods under
`spend.limits.v1`. The target is `{"kind":"profile"}` in the connection's
profile. Get optionally accepts a `session_ref` for that profile. Set replaces
both nullable limits using the revision returned by get. A version conflict
includes the confirmed settings in `error.data.current`. Amounts use integer
millionths of USD at the deployment's configured model prices.
See the [spend limits contract](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R196BC347_PROVIDER_SPEND_LIMITS.md) for the request and balance fields.

### `approval/respond`

Purpose:

- answer an `approval/requested` event

Minimum params:

- `session_id`
- `approval_id`
- `decision`

Optional params from accepted `UPCR-2026-001`:

- `approval_scope`
  String registry with initial values `request`, `turn`, and `session`.
  Scope is advisory in v1alpha1 and must not silently create persistent allow
  rules.
- `client_note`
  Human-readable client note for audit/display. Servers must not require it.

A `spend` approval accepts one explicit decision from the profile owner or an
authorized administrator. Omit `approval_scope` or use the request scope.
A successful reply with `runtime_resumed: false` confirms the stored decision.
Provider admission rechecks the terms before spending. See
[UPCR-2026-R196BC347](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R196BC347_PROVIDER_SPEND_LIMITS.md).

### `user_question/respond`

Purpose:

- answer a `user_question/requested` event

Minimum params:

- `session_id`
- `question_id`
- `answers`
  Per-question answer list, one entry per question in the originating
  `user_question/requested` event, in question order. Each entry carries:
  - `selected_labels` — selected option label(s). Empty when the user supplied
    only free text. For a single-select question this is 0 or 1 entries; for a
    `multi_select` question it is 0..N. Labels must match the option labels from
    the request.
  - `free_text` — optional string from the free-text "Other" escape hatch.

Optional params (governed by accepted `UPCR-2026-023`):

- `client_note`
  Human-readable client note for audit/display. Servers must not require it.

### `diff/preview/get`

Purpose:

- fetch the canonical diff preview for one pending proposal

Minimum params:

- `session_id`
- `preview_id`

### `task/output/read`

Purpose:

- fetch recent task output or resume from a cursor/offset

Minimum params:

- `session_id`
- `task_id`
- optional `cursor`
- optional `limit_bytes`

Result fields (subset relevant to this spec; see `TaskOutputReadResult` for
the full struct):

- `output_files` — list of output paths, including an empty array for a task without files.
- `source` — open snake_case enum identifying the read source. Today's
  runtime always emits `runtime_projection`; future sources (e.g. a
  disk-routed stdout/stderr stream) will introduce additional variants.
  Clients MUST NOT switch on this enum to decide whether the cursor is a
  stable byte-stream offset or an advisory snapshot offset; use
  `is_snapshot_projection` for that.
- `cursor` / `next_cursor` — byte offsets into the returned text window.
  When `is_snapshot_projection` is `true` the offsets are interpreted within
  the snapshot served by this response; when it is `false` the offsets are
  stable positions in the live byte stream the source exposes (see
  `is_snapshot_projection` below).
- `live_tail_supported: bool` — whether the read *source* has a live-tail
  mode (i.e. whether `task/output/delta` notifications can be expected for
  the same task). Today's `runtime_projection` source always reports
  `false`.
- `is_snapshot_projection: bool` — required, governed by accepted
  [UPCR-2026-006](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_006_TASK_OUTPUT_SNAPSHOT_PROJECTION.md).
  When `true`, the response was projected from a point-in-time snapshot of
  the task ledger; `cursor` / `next_cursor` are advisory across reads
  because a fresh `task/output/read` may project a different snapshot.
  When `false`, the response was sourced from a live byte-monotonic stream
  and `next_cursor` is a stable resume offset. Today's runtime always emits
  `is_snapshot_projection: true`.
- `limitations` — free-form list of `{ code, message }` entries describing
  source-specific caveats (e.g. `live_tail_unavailable`,
  `disk_output_unavailable`). Clients MUST NOT rely on specific `code`
  values as a contract for snapshot vs. live-tail semantics; that contract
  is carried by `is_snapshot_projection`.

### `task/list`

Capability-gated by accepted `UPCR-2026-005`. Servers expose it only when
`harness.task_control.v1` is advertised in `UiProtocolCapabilities`.

Purpose:

- enumerate tasks the runtime tracks for one session, with one entry per task
  including lifecycle/runtime state, optional child-session linkage, and output
  cursors. Primary consumer is the `/ps`-style task panel.

Minimum params:

- `session_id`
- optional `topic` — sub-topic suffix appended as `<session>#<topic>` for
  grouping; the server falls back to the bare session if omitted or empty

Result fields:

- `session_id` and optional `topic` echoed from the request
- `tasks` — array of task snapshots; each entry's `state` is the canonical
  `TaskRuntimeState` (the same enum as `task/updated`), so cancelled tasks
  surface as `cancelled` per accepted `UPCR-2026-004`

Errors follow the v1 taxonomy (see § 10):

- `runtime_unavailable` with `data.kind = "runtime_unavailable"` when the
  server has no task supervisor wired

A `task/list` request for an inactive or unknown session returns an empty
`tasks` array rather than `unknown_session`, matching how the
`SessionTaskQueryStore` snapshot already handles missing supervisors.

### `task/cancel`

Capability-gated by accepted `UPCR-2026-005`. Maps to
`TaskSupervisor::cancel(task_id)` (via `SessionTaskQueryStore::cancel_task`,
which dispatches to the owning supervisor) and preserves the cancel-race
guard from PR #709: once a task transitions to `cancelled`, later runtime
state transitions cannot overwrite it. Re-entrant cancel of an
already-terminal task surfaces as the `task_already_terminal` error rather
than a second success — the supervisor *state* is the idempotent invariant,
not the wire response.

Purpose:

- cancel a single tracked task and return its final wire state

Minimum params:

- `task_id`
- `session_id` — wire-optional but validated as required at handler time;
  omitting it returns `invalid_params` so clients cannot cross-cancel tasks
  across sessions
- optional `profile_id` — forwarded to the connection-profile validator

Result fields:

- `task_id` echoed from the request
- `status` — canonical `TaskRuntimeState` value; cancelled tasks surface as
  `cancelled` per accepted `UPCR-2026-004`

Errors follow the v1 taxonomy (see § 10):

- `unknown_task` when the supervisor has no task with that id, or the task is
  scoped to a different session than the request
- `invalid_params` with `data.kind = "task_already_terminal"` when applied to
  a task already in a terminal state (including a task that was already
  cancelled)
- `invalid_params` (with the existing `expected_profile_id` /
  `actual_profile_id` data fields) when the connection profile does not match
  the requested `session_id` or `profile_id`. The taxonomy reuses
  `validate_session_scope`, which the rest of the AppUi command surface
  already returns as `invalid_params` for profile mismatches

### `task/restart_from_node`

Capability-gated by accepted `UPCR-2026-005`. Maps to
`TaskSupervisor::relaunch(task_id, opts)` for operator-triggered relaunch of a
previously failed or terminal task, optionally beginning from a specific
pipeline node.

Purpose:

- relaunch a tracked task from a chosen node and return the supervisor-assigned
  successor task id

Minimum params:

- `task_id`
- optional `node_id` — pipeline node id to resume from; forwarded to
  `RelaunchOpts.from_node`
- `session_id` — wire-optional but validated as required at handler time,
  same rule as `task/cancel`
- optional `profile_id` — forwarded to the connection-profile validator

Result fields:

- `original_task_id` echoed from the request
- `new_task_id` — supervisor-assigned id of the relaunched successor
- optional `from_node` — echoed when the supervisor accepted the requested
  node

Errors follow the v1 taxonomy (see § 10):

- `unknown_task` when the supervisor has no task with that id, or the task is
  scoped to a different session than the request
- `invalid_params` with `data.kind = "task_still_active"` when applied to a
  non-terminal task
- `invalid_params` (with the same `expected_profile_id` / `actual_profile_id`
  data fields documented for `task/cancel`) when the connection profile does
  not match the requested `session_id` or `profile_id`

### Runtime, Auth, And LLM Profile Inspection

Accepted `UPCR-2026-017` adds the dashboard-equivalent inspection and
onboarding command surface below. These commands are additive and appear in
`UiProtocolCapabilities.supported_methods` only when implemented by the server.
Clients must use that method list to enable or disable slash commands.

`client_hello`:

- optional first request on any transport
- required for stdio clients that need feature-token negotiation equivalent to
  WebSocket `X-Octos-Ui-Features` / `ui_feature`
- params:

  ```json
  {
    "transport": "stdio",
    "client": { "name": "octoscode" },
    "supported_features": [
      "approval.typed.v1",
      "session.workspace_cwd.v1",
      "context.lifecycle.v1"
    ]
  }
  ```

- result:

  ```json
  {
    "type": "server_hello",
    "transport": "stdio",
    "client_transport": "stdio",
    "client": { "name": "octoscode" },
    "capabilities": {
      "version": {
        "protocol": "octos-ui/v1alpha1",
        "schema_version": 1,
        "jsonrpc": "2.0"
      },
      "capabilities_schema_version": 2,
      "supported_features": ["approval.typed.v1"],
      "supported_methods": ["session/open"],
      "supported_notifications": ["turn/started"]
    }
  }
  ```

- if `supported_features` is omitted or empty, the server preserves the
  connection's existing feature negotiation state
- if `supported_features` is present, the server rebuilds negotiated
  capabilities from those tokens and the current transport

`config/capabilities/list`:

- returns the same `UiProtocolCapabilities` schema advertised by
  `session/open`, but without requiring a session to be opened first
- servers that support local solo onboarding advertise
  `profile/local/create` in `supported_methods` and
  `profile.local_create.v1` in `supported_features`
- servers that support server-owned permission inspection advertise
  `permission.profile.v1`; servers that expose the extended runtime policy
  stamp advertise `runtime.policy_stamp.v1`
- unauthenticated stdio servers must omit `auth/me`, `auth/logout`,
  `content/list`, `content/delete`, `content/bulk_delete`, `memory/*`,
  `cron/*`, and `smart_home/*` from `supported_methods` and list them under
  `unsupported` with a reason; direct calls to those methods still return the
  typed `auth_unavailable` error with code `-32120`

`profile/list`, `profile/set_default`, `profile/delete`:

- server-owned profile management RPCs (gated by `profile.manage.v1`; never
  exposed to session-ingress connections)
- `profile/list`: lists accessible profiles from `ProfileStore` along with
  `default_profile_id` (`include_sub_accounts` optional, default `false`).
  Host-scoped or non-admin profile-bound connections see only their own
  authorized profile scope
- `profile/set_default`: requires local solo mode or admin identity; validates
  that `profile_id` exists and persists it as the machine's global default
- `profile/delete`: requires local solo mode or admin identity; refuses
  deleting `_main` or a host-scoped profile; deletes the profile from
  `ProfileStore`, invalidates cached `ProfileRuntime` and `SessionRuntime`
  entries immediately, and clears the default pointer if it pointed to the
  deleted profile

`peer/updated` (gate `peer.autonomous.v1`):

- durable server-to-client passive lifecycle notification emitted when the
  server opens and runs a staged peer session autonomously via
  `SessionRuntimeCache` (`status`: `staged`, `started`, `completed`, `failed`,
  `closed`), routed on the originating `session_id` while carrying the peer's
  `peer_session_id`, `topic`, `slug`, `profile_id`, and optional `turn_id`
- `peer/staged` continues to be emitted for legacy client compatibility with
  optional `server_autonomous: true` so autonomous-aware clients avoid sending
  duplicate `session/open` + `turn/start` requests

`profile/local/create`:

- local-only no-OTP solo onboarding command
- request (legacy shape, still fully supported):

  ```json
  {
    "name": "Ada Lovelace",
    "username": "ada",
    "email": "ada@example.com"
  }
  ```

- request (additive shape, negotiated via two independent capability
  features):

  ```json
  {
    "name": "Ada Lovelace",
    "requested_id": "glm",
    "make_default": true
  }
  ```

- field notes (matches implementation; audit 2026-08-21):
  - `requested_id` (optional, gated by `profile.local_create.requested_id.v1`):
    meaningful profile id typed during onboarding; normalized (lowercased,
    non-`[a-z0-9-]` collapsed to `-`) and uniqueness-suffixed server-side
    (`glm`, `glm-2`, …). Absent → server derives the id from `username`
    (legacy shape) or generates one
  - `make_default` (optional, gated by the separate
    `profile.local_create.default.v1` feature): when `true`, the server
    records this profile as the machine's global default — the profile a
    bare launch resolves to in a folder with no sticky profile yet.
    Omitted from the wire when unset so older servers receive an unchanged
    shape
  - `username` and `email` are optional in the current implementation: a solo
    local profile does not require an owner username or email when
    `requested_id` is supplied

- result:

  ```json
  {
    "profile_id": "ada",
    "user_id": "ada",
    "name": "Ada Lovelace",
    "username": "ada",
    "email": "ada@example.com",
    "created": true,
    "runtime_mode": "solo"
  }
  ```

- the server creates or returns one local owner `User` plus matching
  `UserProfile`; `profile_id` is derived from the normalized username
- email is metadata only; this command MUST NOT call `auth/send_code`,
  `auth/verify`, SMTP, or any `AuthManager` OTP flow
- idempotent for the same normalized username, name, and email
- rejects username collisions with different local owner metadata using
  `invalid_params` and `data.kind = "profile_local_collision"`
- rejects invalid name, username, or email using `invalid_params` and
  `data.kind` values `profile_local_invalid_name`,
  `profile_local_invalid_username`, or `profile_local_invalid_email`
- rejects non-local/non-solo runtimes using `permission_denied` and
  `data.kind = "profile_local_unsupported"`

`session/status/read`:

- returns runtime status for the selected profile/session plus a runtime policy
  stamp containing provider/model/profile/tool/sandbox-visible state
- requires an existing session in the authenticated canonical scope; empty,
  unknown, and deleted IDs return `unknown_session`, and an authenticated
  cross-profile call returns the `session/open` scope-mismatch error. See
  UPCR-2026-RC81B9296.
- when `context.lifecycle.v1` is advertised, also returns compact context
  inspection fields:
  - `context_state`: active model-visible context generation, transcript hash,
    checkpoint/compaction IDs, token estimate, item count, and recovery state
  - `context`: the compact lifecycle status envelope containing the active
    `context_state` plus compaction count and the most recent compaction
    record
- `context.lifecycle.v1` is advertised by `config/capabilities/list` when the
  backend can expose backend-owned context state for AppUI turns. Clients should
  render this state from `session/status/read` and must not infer it from chat
  rows or local transcript heuristics.
- When `context.semantic_cache.v1` is also negotiated, `context_state` may
  include `cache_epoch_id`, `last_cache_invalidation_reason`, `semantic_head_id`,
  and `semantic_head_kind`. These are opaque, display-only diagnostics owned
  by the backend; clients must not put them into model prompts or use them to
  choose compaction boundaries. Missing fields do not establish a cache hit
  or miss. See [UPCR-2026-029](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_029_SEMANTIC_CONTEXT_CACHE_DIAGNOSTICS.md).
- `session/open`, `session/hydrate`, legacy REST-bridge
  `session/status.get`, and `turn/state/get` also include `context` and
  `context_state` when `context.lifecycle.v1` is available.
  `session/status.get` returns the same `context_state` both at top level and
  under `status.context_state` so legacy status-object renderers can still read
  the value from the status body. AppUI JSON-RPC clients should use
  `session/status/read`; `session/status.get` is not an alias for that method.
- A connection with no feature header follows the first-server-slice discovery
  behavior from `UPCR-2026-007`: context snapshots and lifecycle notifications
  are available. Once a client sends any feature header, `context.lifecycle.v1`
  is opt-in and the server must not send context snapshots or lifecycle events
  unless that feature was negotiated.
- Context inspection must use the canonical profile/session store. A profiled
  coding session must not read the top-level daemon session store if its
  turns persist into a `ProfileRuntime` session manager.
- `runtime_policy_stamp` contains the server-effective values:

  ```json
  {
    "runtime_mode": "solo",
    "profile_id": "ada",
    "workspace_root": "/Users/ada/project",
    "approval_policy": "never",
    "sandbox_mode": "danger-full-access",
    "permission_profile": "danger_full_access",
    "filesystem_scope": "host",
    "network": "allowed",
    "tool_policy_id": "profile",
    "mcp_servers": [],
    "memory_scope": "profile-session"
  }
  ```

  Example `context` payload:

  ```json
  {
    "schema": "octos.context.lifecycle.v1",
    "state": {
      "session_id": "ada:local:tui#coding",
      "thread_id": null,
      "generation": 8,
      "transcript_hash": "sha256:...",
      "last_checkpoint_id": "ctxchk_000008",
      "last_compaction_id": "ctxcmp_000001",
      "token_estimate": 4231,
      "item_count": 17,
      "recovery_state": "exact"
    },
    "compaction": {
      "count": 1,
      "last": {
        "compaction_id": "ctxcmp_000001",
        "checkpoint_id": "ctxchk_000008",
        "status": "installed",
        "policy_id": "compact-context-v1",
        "trigger": "pre_turn",
        "input_generation": 7,
        "output_generation": 9,
        "input_transcript_hash": "sha256:...",
        "replacement_transcript_hash": "sha256:...",
        "installed_transcript_hash": "sha256:...",
        "input_item_count": 42,
        "retained_count": 16,
        "dropped_count": 26,
        "summary_item_id": "ctxitem_000043",
        "token_estimate_before": 8012,
        "token_estimate_after": 4231,
        "error": null
      }
    }
  }
  ```

`permission/profile/list`:

- request includes `session_id`
- requires an existing session in the authenticated canonical scope; it never
  creates an implicit default for an empty, unknown, or deleted ID
  (UPCR-2026-RC81B9296)
- legacy no-runtime raw IDs use a durable owner marker only for genuinely new
  canonical storage identities; existing unowned transcripts in any raw/default,
  active, or segmented layout cannot be claimed in either bare-first or alias-first
  order. Base/`#default` aliases share
  the marker, long IDs use bounded hash-suffixed
  filenames, and missing/corrupt/mismatched markers fail closed
- returns `current` plus server-supported permission profiles
- after a failed replacement, LIST can recover the previously saved selection by
  validating the exact existing record (UPCR-2026-R6E885387). A missing or
  unreadable record leaves the session in error. Recovery does not retry SET.
- a successful explicit selection survives Core restart; only a missing durable
  record inherits the configured server default (UPCR-2026-R2E4C10A7)
- omitted and explicit `default` topics share the durable record, payload identity,
  cache, generation key, existence preflight, and runtime invalidation; SET evicts
  and bootstrap-generation-fences both exact runtime spellings. Over-limit sidecar
  components use bounded hash-suffixed paths in a `~` namespace disjoint from
  literal encodings, without relocating valid legacy paths or colliding with a
  short raw ID named like the bounded stem.
  Base deletion unlinks every sidecar in the verified authorized scope without
  parsing doomed records, and clears matching cache/in-flight-read generations;
  ordinary corrupt-record reads still fail closed
- local solo servers MAY include `danger_full_access`; tenant/cloud servers
  must omit it or reject attempts to select it

`permission/profile/set`:

- request includes `session_id` and partial `update`
- validates authenticated session ownership and real existence before changing
  state; cross-scope calls make no mutation, while empty, unknown, and deleted
  IDs return `unknown_session` (UPCR-2026-RC81B9296)
- persists the complete mode/network/approval selection atomically before
  updating memory or returning success; a durable write failure returns
  `session_permission_io`, poisons the in-process selection, and invalidates the
  cached runtime rather than continuing with wider cached permissions
- once admitted, the complete write→session-anchor→runtime-invalidation operation
  is owned by a bounded application task (64 slots), retains the session mutation
  guard, and survives RPC cancellation/disconnection. Capacity is rejected before
  the first write; a successful RPC response still follows invalidation
- corrupt, partial, misplaced, unsupported-version, or unreadable durable records
  fail closed (`session_permission_invalid` or `session_permission_io`), never as
  a legacy default; recovered dangerous choices are revalidated against the
  current runtime mode (UPCR-2026-R2E4C10A7)
- accepted `mode` values are `read_only`, `workspace_write`, and
  `danger_full_access`
- accepted `update.approval_policy` values are `on-request`, `on_request`,
  `ask`, and `never`; clients use `on-request` to clear a previous `never`
  selection and return to approval-gated behavior
- `danger_full_access` means `approval_policy=never`,
  `sandbox_mode=danger-full-access`, `filesystem_scope=host`, and
  `network=allowed`
- dangerous full-host access is rejected outside local solo mode using
  `permission_denied` and `data.kind = "permission_profile_disallowed"`
- host-managed external connections do not advertise SET/LIST or
  `permission.profile.v1` in hello, config capabilities, direct open results, or
  recipient-side live/replayed SessionOpened projections; shared ledger records
  keep the host view. Direct calls still return `external_method_denied`. Host/admin advertisements
  are unchanged (UPCR-2026-R63A91C4E)

`auth/status`, `auth/send_code`, `auth/verify`, `auth/me`, `auth/logout`:

- expose the email OTP login flow used by the dashboard
- use structured errors for invalid OTP, expired OTP, and unauthenticated state
- unauthenticated stdio does not advertise the auth-bound `auth/me` method;
  callers that invoke it anyway receive `-32120` with
  `data.kind = "auth_unavailable"`

`profile/llm/catalog`:

- returns the dashboard provider catalog, including model family, model name,
  official provider routes, alternate provider routes such as AutoDL or
  WiseModel, and custom OpenAI-compatible route support
- A family's model row can include optional booleans `supports_vision` (image
  input) and `supports_tools` (function calling) for its official route. A
  missing field means unknown. An explicit false means unsupported. These
  declarations describe model features. A family's optional `default_base_url`
  identifies its registered endpoint when set. Session permissions govern tool use.

`profile/llm/upsert`:

- persists the selected family/model/route into dashboard-compatible profile
  JSON under `config.llm.primary`
- stores secret material only through `config.env_vars` keys; user-facing
  artifacts and captures must redact secret values
- when `set_primary: false` and the profile already has a primary model, the
  server appends or replaces the selection under `config.llm.fallbacks[]`.
  Replacements match by family, model, route id, and base URL. If the profile
  has no primary model yet, the server promotes the first upsert to primary so
  coding sessions always have an effective default model.

`profile/llm/list`, `profile/llm/select`, `profile/llm/delete`,
`profile/llm/test`, `profile/llm/fetch_models`:

- provide the model/provider management surface used by TUI onboarding and
  slash-command flows
- successful `profile/llm/select`, `upsert`, and `delete` persist the profile
  selection and replace its runtime for the next turn, including profiles
  loaded at startup. Active turns retain their original provider and context.
  The choice is a profile default shared by its sessions, not a per-session override.
- `applied` reports persistence; `runtime_disposition` reports `reloaded`,
  `deferred` (no runnable selection), `persisted_but_not_live` (with
  `runtime_error`), or `unchanged`. `restart_required` is false for store-backed
  replacements. Clients must not infer restart from a cached runtime model
  differing from the saved default. Failed replacements never restore a
  retired startup provider; a later turn retries bootstrap.
- `profile/llm/test` must execute a minimal provider API probe using either
  the supplied raw `api_key` or the saved `route.api_key_env` value from the
  profile. It returns the same mutation-shaped provider state as
  `profile/llm/upsert`, but `applied` means “connection verified”, not
  “profile saved”. Failed probes return `applied: false` plus optional
  `message` and `error` fields; clients must clear in-flight test state and
  keep the provider editable/retryable.

`skill/action/list`:

- requires `session_id`; accepts optional `profile_id`, `surface`, and `tags[]`
- bootstraps the session's profile runtime and returns manifest actions loaded
  for that runtime
- returns `{ profile_id, session_id, count, actions }`
- each action includes `id`, `skill_id`, `label`, `execution`, optional
  `description`, `tags[]`, `surfaces[]`, `input_schema`,
  `ui_schema`, and `available`
- `skill_dir` is server-only and is never returned to AppUI clients
- when `surface` is present, actions with an empty `surfaces[]` remain
  eligible; actions with non-empty `surfaces[]` must include the requested
  surface
- every requested tag must be present in the action's `tags[]`
- actions bound to tools that are unavailable in the session runtime are not
  listed; clients must treat the list as server truth for the current session
- when a negotiated connection lacks `skill.action_jobs.v1`, actions declared
  with `execution: "background"` are omitted; synchronous actions remain
  available through `skill.actions.v1`

`skill/action/invoke`:

- requires `session_id` and `action_id`; accepts optional `profile_id` and
  `arguments`
- `action_id` may be either the manifest action id (`source.import`) or the
  skill-qualified id (`mofa-notebook-source/source.import`)
- the server resolves the session runtime and invokes only its loaded manifest
  binding; clients cannot override the
  backend tool name, input mode, or file-materialization mode at call time
- `single` input mode forwards the JSON object in `arguments` to the bound tool
- `file_each` input mode requires `arguments.paths[]` and invokes the bound
  tool once per materialized path, inserting each path into `file_argument`
  (default `path`)
- `file_materialization` is manifest-owned and defaults to `raw`:
  `raw` forwards each string unchanged; `workspace_relative` copies owned upload
  references into `<workspace>/uploads/` and passes workspace-relative paths
  including images; `turn_media` uses the existing chat-turn media behavior
  where non-images become workspace paths and images use the vision-readable
  upload path
- result shape is `{ action_id, ok, results }`; `file_each` also includes
  `materialized_paths`
- each `results[]` entry contains `success`, `output`, `file_modified`,
  `artifacts[]`, and `structured_metadata`; `file_modified` is an opaque
  session-workspace handle or `null`, and each artifact contains `handle`,
  `display_name`, `media_type`, and `size`
- `ws/...` artifact handles require the owning `session_id` when fetched;
  clients must not interpret the handle payload or accept raw absolute paths
- files missing from or outside the session workspace are omitted from
  `artifacts[]`
- when the manifest action declares `execution: "background"`, response shape
  is `{ action_id, ok, batch_id, jobs }`; each `job_id` equals its supervised
  `task_id`, and `skill/action/job/updated` is derived from that task's state
  transitions
- each queued job checks the session permission generation before it starts. A
  change since admission cancels the job, including remaining items in a batch.
  The cancellation appears in job reads, lists, and update notifications.
- background actions require `skill.action_jobs.v1`; direct invocation without
  that negotiated capability fails with `method_not_supported`

`skill/action/job/list`:

- requires `session_id`; accepts optional `profile_id`, `batch_id`, and
  `action_id` and `include_history`
- returns `{ profile_id, session_id, count, jobs }`
- each job is the latest persisted snapshot for that `job_id`; by default, dismissed jobs and predecessors with a linked successor are excluded before applying the history limit and optional filters
- job status is one of `queued`, `running`, `succeeded`, `failed`,
  `cancelled`, or `abandoned`
- queued/running jobs from a previous server process are surfaced as
  `abandoned` after startup recovery; clients must not assume automatic resume
- job list/read, replay, and live notification delivery are scoped by both
  `profile_id` and `session_id`; equal bare session IDs in different profiles
  must not expose each other's jobs

`skill/action/job/read`:

- requires `session_id` and `job_id`; accepts optional `profile_id`
- returns `{ job }` with the latest persisted snapshot
- dismissed jobs remain readable by ID, including their original status, result or error and UTC RFC 3339 `dismissed_at`
- missing jobs return a typed AppUI error rather than an empty success payload

`skill/action/job/dismiss`:

- discover the method in `supported_methods` on an authenticated WebSocket with job access; it takes the same parameters and returns the same `{ job }` shape as read
- records the first dismissal in the existing task ledger and emits one job update; repeat requests return the same timestamp, including after reconnect or server restart
- only completed, failed and cancelled supervisor tasks qualify; a parked task projected as `abandoned` can still resume and is rejected with `skill_action_job_not_terminal`
- a job outside the selected profile/session is not found; dismissing a job never runs its action or changes its outcome

`skill/action/job/retry` takes an authenticated WebSocket request with `session_id`, `job_id` and optional `profile_id`. Discover it through `supported_methods`. Only a failed legacy background job can be retried. Core checks the installed action, the declaring plugin and the session's current tool permissions, then uses the stored tool input. Each predecessor has one successor. Repeated requests return that successor in `{job}`, after reconnecting and reopening the same session workspace, including after a server restart. A failed successor may itself be retried.

The predecessor update carries `superseded_by` before the successor update with `retry_of` and an incremented `attempt` (the original is attempt 1). The default list hides completed links. Use `include_history: true` on list to include superseded and dismissed jobs within the retained listing, or read an individual job by ID.

`skill/action/job/updated`:

- server notification derived from every supervised task transition carrying
  skill-action projection metadata
- payload is `{ profile_id, session_id, job }`
- the `job` object uses the same wire shape returned by
  `skill/action/job/list` and `skill/action/job/read`

`mcp/status/list` and `tool/status/list`:

- return server-owned MCP and tool state so clients do not inspect backend
  config, provider config, MCP config, tool registry, memory, or sandbox state
  directly

`mcp/connector/create`, `mcp/connector/update`, `mcp/connector/delete`,
`mcp/connector/set_enabled`, `mcp/connector/reconnect`, and `mcp/connector/test`
(UPCR-2026-062, gate `mcp.connector.manage.v1`):

- These methods mutate only the
  session's authorized profile. They require the same profile-write scope as
  provider saves; host-managed external and session-ingress clients are denied.
- Stdio accepts only a deployment `allowlist_entry_id`, never arbitrary command,
  args, or env. HTTP accepts no static secret headers. Responses and audit
  records never contain secrets.
- `mcp/status/list` remains available without this gate and reports real
  disabled/connected/failed/closed state from the profile's live MCP client.
- Limits: 32 connectors per profile and one explicit reconnect per connector
  every 5 seconds. Mutations use the existing next-turn runtime transition.

Chat connector consent is available to an interactive WebSocket client that requests
both `mcp.chat_consent.v1` and `approval.typed.v1`. For a canonical Chat in its
authorized profile, `mcp/status/list` adds `chat_access` with `enabled` and
`always_allowed_tools` to eligible connector rows. A persisted ID must be unique
across all configured rows, including disabled and legacy rows. Chats start with
every connector off. `mcp/chat/set_access` takes `session_id`, `connector_id`
and a boolean `enabled`. `mcp/chat/forget_tool` takes the same IDs and a
`tool_name`. Both return the IDs and the updated `chat_access`.

An MCP approval carries `typed_details.kind = "mcp_tool"` and
`typed_details.mcp_tool = {connector_id, tool_name, arguments}`. An interactive
client may approve once, deny, or approve with `approval_scope = "chat_connector_tool"`
to remember that exact tool for the current grant. Revoking the grant, disabling
or deleting the connector, and changing its transport invalidate prior authority.
Attempts to answer with a broader scope fail. For queued or in-flight calls,
see [the Chat connector consent contract](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R0B2F353C_CHAT_CONNECTOR_CONSENT.md).

`mcp/oauth/*` (UPCR-2026-062, gate `mcp.oauth.v1`, PR2):

- `start`, `complete`, `cancel`, and `revoke` use one-time, 10-minute flows bound
  to session/profile. The preferred redirect is the allowed web Origin plus
  `/oauth/mcp/callback`; `manual_callback_url` is the no-origin fallback.
- Tokens are profile+URL namespaced in OS keyring or a 0600 encrypted data-dir
  fallback, never returned by OUP or written to profile JSON.

### Coding Tool Contract Inspection

Proposed `UPCR-2026-020` extends the existing runtime inspection methods for
Codex-compatible coding sessions. The tools described here are model-visible
backend tools, not AppUI client commands. TUI and web clients render the
contract and warnings; they do not invoke these tools directly.

Capability feature:

- `coding.tool_contract.v1`

Optional capability feature flags:

- `coding.patch_tool.v1`
- `coding.exec_session.v1`
- `coding.plan_tool.v1`
- `coding.user_input_tool.v1`
- `coding.subagent_aliases.v1`
- `coding.image_view.v1`
- `coding.dynamic_tool_search.v1`
- `coding.image_generation.v1`

`session/status/read`:

- when `coding.tool_contract.v1` is negotiated,
  `runtime_policy_stamp` includes the effective server-owned coding tool
  contract fields:

  ```json
  {
    "tool_contract_id": "codex-compatible-coding-v1",
    "tool_contract_version": "1",
    "model_toolset": "coding",
    "dynamic_tool_discovery": "enabled"
  }
  ```

`tool/status/list`:

- when `coding.tool_contract.v1` is negotiated, the result includes
  `coding_tool_contract`
- `coding_tool_contract.required_tools[]` entries describe the effective
  model-visible tool name, category, status, backend implementation or alias,
  capability flag, and policy state
- `available` includes authorized capabilities reachable through the fixed
  `run_tool` gateway. It does not require a separate direct tool declaration;
  the default model request still advertises only the four common tools and
  two gateways. Policy-denied and unavailable capabilities remain excluded.
- `coding_tool_contract.missing_required_tools[]` lists any required
  Codex-parity tools that the backend cannot expose for the effective profile

Initial Codex-parity tool names:

- P0: `apply_patch`, `exec_command`, `write_stdin`, `update_plan`,
  `request_user_input`, `spawn_agent`, `send_input`, `resume_agent`,
  `wait_agent`, and `close_agent`
- P1: `view_image`, `tool_search`, and `tool_suggest`
- P2: generic `image_generation`

Native `send_input` / `resume_agent` receipts distinguish queued work from
completed work. A continuation returns its execution ID as `resumed_agent_id`;
the preceding execution remains terminal and the successor carries
`relaunched_from`. `context_session_key` in native task projection metadata and
worker status identifies the retained logical context; it does not reopen the
predecessor's terminal child stream. Persisted task metadata without an attached native executor
must return an error, not a successful recorded-only or spawned-only receipt.
The generic task restart endpoint likewise reports `task_executor_unavailable`
(REST 503 / OUP runtime error) before allocating a successor when no executor is
attached. Peer input retains its existing session and durable queue semantics.

Tool status values:

- `available`
- `aliased`
- `disabled_by_policy`
- `missing`
- `unimplemented`

Required security rules:

- tool contract resolution happens only inside the server-owned session runtime
  factory
- aliases are policy-equivalent to their backend tools
- disabled tools are not advertised to the model
- client UIs must not infer coding tool availability from local files
- WebSocket and stdio return the same tool contract payload

Errors use the existing AppUI taxonomy with these structured `data.kind`
values when applicable:

- `tool_contract_unavailable`
- `coding_tool_denied`
- `coding_tool_missing`
- `exec_session_unknown`

### M12 Phase D: Auxiliary RPC

M12 Phase D-1 added thirteen auxiliary JSON-RPC methods that migrated the
non-chat data plane from REST onto the same `/api/ui-protocol/ws` JSON-RPC
connection that already carries chat. See
`docs/adr/m12-phase-d-auxiliary-rest-to-ws.md` for migration rationale,
endpoint inventory, and Phase D-1 → D-5 plan.

Capability feature:

- `auxiliary.rest_to_ws.v1` (`UI_PROTOCOL_FEATURE_AUXILIARY_REST_TO_WS_V1` in
  `crates/octos-ui-protocol/src/ui_protocol.rs`)

Negotiation is **strict opt-in**: a client that does not negotiate the feature
receives `method_not_supported` (`-32004`) on every method below, even when no
feature header is sent. This is what makes Phase D-1 truly additive — clients
that have not been updated cannot trip into the new methods without explicit
negotiation. Phase D-5 retired the corresponding REST routes; clients that
have not migrated now receive `404` from the legacy URLs.

Common error envelope (all methods):

- `unknown_session` (`-32100`) with `data.session_id` — session-scoped methods
  when the addressed session is not in the server's session table
- `resource_not_found` (`-32170`) with `data.resource_type = "content"` and
  `data.identifier` — non-session methods (content/*) when the addressed row
  is missing
- `invalid_params` (`-32602`) — schema validation failure, including
  per-method caps and validation rules (see individual entries below)
- `runtime_not_ready` — REST 503 (gateway-proxied method on a standalone
  server)
- `auth_unavailable` (`-32120`) — content methods called without a usable
  identity (the dispatcher additionally closes the WS connection with
  `1008 auth_expired` so the client's auth-expired flow can clear the token)
- `method_not_supported` (`-32004`) — capability not negotiated
- `internal_error` (`-32603`) — REST 5xx other than 503; non-JSON REST body

The dispatcher also surfaces `data.rest_status` (REST status code) and an
optional `data.detail` field (REST handler's human-readable error text,
capped at 2 KiB) so panels can render REST-source error messages without a
second round trip.

Request param Rust types live in `crates/octos-ui-protocol/src/ui_protocol.rs`
(`SessionListParams`, …, `ContentBulkDeleteParams`, along with actively used
response types such as `SessionListResult`); the server dispatcher emits the
JSON result shapes specified below directly.

#### `session/list`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions`
- Params type: `SessionListParams` — `{}` for the legacy per-profile/global
  listing. With `session.workspace_cwd.v1` negotiated, an optional `cwd`
  scopes the listing to that project's `<cwd>/.octos/<profile>` store, and
  an optional `profile_id` names the profile whose store to read, under the
  same scope rules as `session/open`: a user connection may only restate
  its own profile (anything else is an `auth_scope_violation`), an
  admin/token connection uses it to name the profile it opens sessions
  under, and an unregistered profile is `cwd_runtime_unavailable`.
- Result type: `SessionListResult` — `{ sessions: SessionInfo[] }`. The
  `sessions` field forwards the JSON body of the legacy REST handler
  verbatim (one `SessionInfo` per entry). When — and only when — the
  server actually scoped the listing to a project store, the result also
  carries `workspace_root` (the canonical root) and `profile_id` (whose
  `<workspace_root>/.octos/<profile_id>` store was read). A `{cwd}` request
  to a server with `appui.sessions_in_cwd` off, or one that predates it,
  returns the legacy global listing without them; a client must not place
  rows under a workspace unless the result attests that scope.
- With `session.work_mode.v1` negotiated, every row carries `work_mode`
  (`"chat" | "code"`, `UPCR-2026-R6982BEFC`); without it, no row does.
- `{ work_mode: "chat", profile_id? }` lists a profile's chats
  (`UPCR-2026-R1EFC56A3`). It requires `session.chat_workspace.v1`; without it
  the request fails with `invalid_params`, `data.kind = "feature_required"`.
  No `cwd`, `workspace_id` or `cursor` may accompany it, and `work_mode:
  "code"` is refused. `profile_id` follows the same scope rules as above.
  Rows are `SessionInfo` plus `work_mode: "chat"` and the chat's
  `workspace_root`, newest first. The result attests `work_mode: "chat"` and
  `profile_id`; it is not paginated.
- Enumeration is read-only: a missing store returns an empty list without
  creating directories or changing the folder's active profile or global
  default. Existing flat and per-user history remains readable without
  write access to the store. Actual session writes bootstrap their own store.
- Errors: collection endpoint; an unexpected 404 surfaces as
  `resource_not_found` with `data.resource_type = "session"` rather than
  `unknown_session`.

#### `session/chat/create` (UPCR-2026-R1EFC56A3)

- Gate: `session.chat_workspace.v1` (strict; `method_not_supported` without
  it). Not available over stdio.
- Params type: `ChatCreateParams` — `{ session_id, profile_id }`. The id must
  be `<profile_id>:api:<chat>` with no topic, otherwise `invalid_params`,
  `data.kind = "chat_session_id_invalid"`. Profile scope is checked as for
  `session/open`.
- Result type: `ChatCreateResult` — `{ session_id, profile_id,
  workspace_root, work_mode: "chat" }`. The server creates the chat's private
  folder and a binding record beside it (mode `0700`), and records the session
  with `work_mode: "chat"`. Profiles that existed before the server started
  keep the original `<profile data dir>/chats/<name>/` layout; a Profile
  registered while the server runs uses the server-level root fixed at
  startup, under `<shared server data root>/chats/` (the same root for split
  registry/runtime roots), so every sandbox already knows the root before its
  profile exists. A client must use the returned
  `workspace_root` and must not derive the path. Creating the same chat again
  returns the same folder. An existing session
  that is not a chat fails with `invalid_params`, `data.kind =
  "session_exists"`.
- The chat's session is fenced to the folder whatever a client asks for:
  scoped file tools with no shared zones, a fixed set of compiled-in tools (no
  shell, network, delegation, plugin or MCP tools), `send_file` only from the
  folder, and the transcript kept in the profile store. Its permission is
  `read_only` with network `deny` until set otherwise, and
  `permission/profile/set` refuses `danger_full_access` or network `allow`
  (`permission_denied`, `data.kind = "chat_permission_bound"`).
  `session/files/read` resolves its files in the folder.
- A chat whose folder is missing or is not a real directory is still a chat:
  it keeps the permission bound, refuses to run, serves no files, and
  `session/open` and `session/chat/create` fail with `permission_denied`,
  `data.kind = "chat_workspace_unavailable"`. This holds for a chat that is
  already open: a cached runtime is re-checked on every reuse, and the
  chat's tools and `send_file` stay pinned to the folder the session was
  admitted with. Deleting the session still deletes a broken chat.
- Deleting the session deletes the folder, the transcript and the record, in
  that order. If one cannot be removed, the delete fails and the session stays
  a chat, so deleting it again retries. `/clear` keeps them.

#### `session/sample/prepare` (UPCR-2026-REF2A0107)

- An authenticated local solo WebSocket advertises this method alongside
  `session/delete` when Chat workspaces and session work modes are available.
- Params are `{ profile_id?, work_mode, files }`. The profile follows the
  connection's scope. `files` contains exactly `invoice.txt`, `expenses.csv`,
  `meeting.md`, `ledger/README.md`, `ledger/ledger.py`, and `ledger/report.py`,
  each a UTF-8 string of at most 8 KiB.
- Result is `{ session_id, profile_id, work_mode, workspace_root }` for an
  ordinary `session/open`. A profile has one sample per mode. Repeat calls
  keep the same directory and files. No model turn starts on prepare.
- Both sample modes use the owned-workspace isolation and read-only default.
  `session/delete` removes the sample workspace and record after any running
  turn ends. The next prepare allocates a new session. See
  [the change request](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_REF2A0107_MANAGED_SAMPLE_WORKSPACES.md).

#### Workspace and SessionRef catalog (UPCR-2026-060)

- Gate: `workspace.session_refs.v1`.
- `workspace/list` returns the authenticated profile's durable Workspace summaries; `workspace/register {path,display_name?}` canonicalizes and registers an existing directory; `workspace/get {workspace_id}` resolves one summary. Registration is limited to the actual `serve --cwd` and explicit `OCTOS_WORKSPACE_ALLOWED_ROOTS`, never implicitly the whole home directory or `/`.
- `session/create {workspace_id,profile_id?}` creates a session in a registered, available Workspace and returns `session_ref` plus `created: true`. `session/open {session_ref}` resumes only and returns `created: false`; an unknown ref is `session_not_found` and never creates a session.
- With this feature negotiated, `session/list {workspace_id?,cursor?,limit?}` returns `SessionRefRecord` rows. Each row has an opaque `session_ref`, legacy `session_id`, optional Workspace summary, `profile_id`, title, timestamps, `storage_kind`, and `active_turn`. An unfiltered catalog includes both cwd-scoped and profile-global records; legacy sessions without reliable cwd remain `workspace_id = null`. `cursor` is an opaque keyset continuation over `(updated_at_ms DESC, session_ref ASC)`, so insertion ahead of a returned page cannot shift the next page's offset.
- A client negotiating both workspace features can still request project history with `session/list {cwd, profile_id?}`. A nonblank cwd selects the existing project-list response unless the request specifies `workspace_id`, `cursor`, or `limit`.
- Catalog migration reads only existing `session-workspaces` and known session metadata. It never crawls the filesystem for `.octos` directories and never rewrites transcripts. Known rows are reconciled in one batch; source activity timestamps and existing refs are preserved, discovery does not set `last_opened_at`, unchanged listings do not rewrite catalogs, and live `active_turn` is projected without a disk write. Malformed, unreadable, or over-8-MiB catalogs fail closed rather than being replaced with an empty catalog.
- External host-managed connections cannot enumerate this catalog, register Workspaces, or create sessions; only the ref already bound to that connection may be resumed. Other refs are refused.
- Legacy clients that do not negotiate the feature keep the old `session/open` and `session/list` paths unchanged. SessionRef fields are additive and only emitted on the negotiated path; `workspace.session_refs.v1` is not enabled by default for stdio clients that send no feature list.
- `session/append_message` (UPCR-2026-042) accepts an optional `session_ref` selecting the Workspace binding: the write follows the connection's own opened binding, an unopened ref is `unknown_session`, and a bare id ambiguous across workspaces fails closed with `ambiguous_session` rather than landing on the last-opened workspace.

#### Authenticated catalog bootstrap (UPCR-2026-R9631FCFB)

- Gate: `catalog.bootstrap.v1`; this strict opt-in feature is not a stdio default. Authentication responses remain unchanged and do not embed a catalog.
- `catalog/bootstrap {workspace_id?,profile_id?,cursor?,limit?}` is the explicit post-auth discovery call. `limit` defaults to 50 and is clamped to 1..=100. The result is `CatalogBootstrapResult`: `connection_scope.profile_ids`, authorized Workspace summaries on the first response (only page-relevant summaries on continuations), typed `SessionRefRecord[] sessions`, optional `next_cursor`, and `summary {workspace_count,session_count,returned_count,has_more}`. Summary totals describe the authorized filtered catalog before pagination.
- `next_cursor` reuses the SessionRef keyset over `(updated_at_ms DESC, session_ref ASC)`, including an admin page spanning profiles. A newly inserted row ahead of an already returned page cannot shift the next page. Existing server-minted refs survive process/browser restarts; browser recents are not an input to discovery.
- An unscoped admin sees every authorized profile rather than an implicit `_main` subset. An authenticated user sees only that user's scope. Host routing and an existing profile-scoped connection cannot be widened with `profile_id`. A Workspace summary's stored `profile_ids` are projected down to the authorized scope.
- The handler reuses the existing persistent Workspace/SessionRef registries and known-session reconciliation; it does not crawl unknown host directories or create a second registry. Empty catalogs return an empty page with zero counts and no cursor.
- External host-managed connections receive `permission_denied` with `data.kind = "external_method_denied"`; their bound-ref resume restriction is unchanged. Clients without the capability receive `method_not_supported` and retain legacy `session/list` behavior.

#### `session/snapshot`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: combined `GET /api/sessions/{id}/status` + `/files` + `/tasks`
  (single bootstrap round trip).
- Params type: `SessionSnapshotParams` — `{ session_id: string, topic?: string }`.
- Result type: `SessionSnapshotResult` — `{ status, files, tasks }`. Each
  field carries the JSON body of the corresponding legacy REST endpoint
  verbatim. The dispatcher fans the three calls out concurrently and
  surfaces the first error.
- Errors: `unknown_session` with `data.session_id` on REST 404.

#### `session/messages_page`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions/{id}/messages`
- Params type: `SessionMessagesPageParams` —
  `{ session_id: string, limit?: number, offset?: number,
  since_seq?: number, topic?: string }`. `limit` defaults to
  `SESSION_MESSAGES_PAGE_DEFAULT_LIMIT` (100) and is clamped to
  `SESSION_MESSAGES_PAGE_MAX_LIMIT` (500); `offset` is clamped to
  `SESSION_MESSAGES_PAGE_MAX_OFFSET` (10 000). These clamps match the
  legacy REST handler.
- Result type: `SessionMessagesPageResult` —
  `{ messages, has_more: bool, next_offset: number }`. `messages` forwards
  the REST handler's `MessageInfo[]`. `has_more` is `true` when the
  returned page is exactly `limit` entries; `next_offset` is `offset + len`.
- Errors: `unknown_session` on REST 404; `runtime_not_ready` on REST 503
  (gateway-proxied method on standalone server). NOTE: the original REST
  contract returned an empty page silently for some 404 cases. The WS
  dispatcher mirrors the REST handler at `handlers.rs:767` / `handlers.rs:783`
  precisely so 404 → `unknown_session` and 503 → `runtime_not_ready`.

#### `session/status.get`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions/{id}/status` (status-pill poller; separate
  from `session/snapshot` so periodic polling does not pay for files/tasks).
- Params type: `SessionStatusGetParams` — `{ session_id: string, topic?: string }`.
- Result type: `SessionStatusGetResult` —
  `{ status: { active, has_deferred_files, has_bg_tasks, ... },
  context_state?: UiContextState }`. The `context_state` field is folded in
  when `context.lifecycle.v1` is also negotiated for the connection (same
  shape as `session/status/read`).
- Errors: `unknown_session` on REST 404.

#### `session/files.list`

Octos 3.0 uses `{ session_id, path?, cursor?, limit? }` to list one
directory under the authorized session root. It returns `{ entries, next_cursor? }`.
Each entry has a workspace-relative `path`, a `name` and a `kind` of
`file`, `dir` or `symlink`. Files may include `size_bytes`. The optional
`modified_at` is the filesystem modification time in RFC 3339 UTC. Clients
must tolerate missing timestamps. Listing a symlink describes the link itself.

The earlier tree interface uses the following fields.

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions/{id}/files`
- Params type: `SessionFilesListParams` — `{ session_id: string }`, plus
  optional tree fields (UPCR-2026-RDA916EB5): `prefix?` (workspace-relative
  directory, default the workspace root), `depth?` (levels below `prefix`,
  default 1 = immediate children, capped at 8), `limit?` (entries per page,
  default 500, capped at 2000), `cursor?` (keyset: the previous page's
  `next_cursor`).
- Result type: `SessionFilesListResult` — `{ files: SessionFileInfo[],
  next_cursor?: string }`. `next_cursor` is present iff more entries
  follow.
- Errors: `unknown_session` on REST 404.
- Tree listing (UPCR-2026-RDA916EB5): the workspace is resolved the way
  `session/files/read` resolves it (the session-bound root is
  authoritative — cwd-bound sessions previously always listed empty). A
  request WITHOUT the optional fields keeps the legacy contract: a flat,
  files-only listing (no directory entries), bounded by the hard depth
  and count ceilings. With any tree field present, entries are
  `{ filename, path, kind, size_bytes, modified_at }` with `path` the
  workspace-relative path accepted by `session/files/read` and `kind`
  `"file"`/`"dir"`, sorted by `path`.
  `.git`/`.svn`/`.hg` and the internal `.octos` store are excluded;
  directory symlinks are never traversed and file symlinks whose canonical
  target escapes the workspace are skipped; `prefix` rejects absolute
  paths, `..`, and `\`, and must canonicalize inside the workspace;
  non-UTF-8 names are skipped (the string protocol cannot address them
  without identity ambiguity). Authorization is unchanged (routed-profile
  gate plus the session-owner check mirrored from `session/files/read`).
  A session that is not a chat never lists any profile's chat folders, even
  when its workspace holds them (UPCR-2026-R1EFC56A3); a `prefix` inside
  them fails with `data.kind = "chat_workspace_reserved"`.

#### Local Git commit for one Code turn

An authenticated client explicitly requests `session.turn_commit.v1`. For a writable, idle Code session with a local repository, `session/turn_commit/prepare` takes `{ session_id, turn_id }` and returns `{ session_id, turn_id, review_id, branch, head, files: [{ path, patch }], suggested_message }`, or the existing receipt. Only complete tool-writer images from the completed turn can authorize a file. The review covers at most 100 paths and 256 KiB of complete UTF-8 patches.

After the user has seen the patch, branch and editable message, `session/turn_commit/apply` takes `{ session_id, turn_id, review_id, message, new_branch }`. Pass null for the current branch or an unused name to create a local branch without changing the checkout. The receipt contains `{ session_id, turn_id, review_id, branch, commit }`. Retry the identical request after disconnect. Scope, exact file-state comparisons, error kinds and publication recovery are specified in [UPCR-2026-RF89F478A](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RF89F478A_CODE_TURN_LOCAL_COMMIT.md).

#### `session/files/read`

- Gate: `session.files.read.v1` (accepted `UPCR-2026-057`).
- Purpose: read-only, bounded download of one explicitly named regular file from the authorized session workspace. Complements `session/files.list`; it is not directory browsing or a general repository filesystem API.
- Params type: `SessionFilesReadParams` — `{ session_id, path, offset?, length? }`.
  `path` is workspace-relative and must not contain absolute roots, backslashes or `..`. `offset` defaults to 0; `length` defaults to and is clamped to 512 KiB (524,288 bytes), and must be nonzero.
- Result type: `SessionFilesReadResult` — `{ session_id, path, size_bytes, offset, eof, mime_type, encoding, content_base64 }`. `encoding` is `"base64"`; only the requested chunk is returned. `size_bytes` is the full file size and `eof` marks whether this chunk reaches the current end. Clients may reassemble binary files in multiple requests.
- Limits: files over 32 MiB return `workspace_file_too_large`. One base64 response stays below the 1 MiB WS frame limit.
- Authorization and containment: the same session/profile workspace owner as #1377. The approved root is canonicalized once (allowing legitimate symlinked ancestors), then on Unix it and every user-controlled relative component are opened relative to a trusted directory descriptor with `O_NOFOLLOW` (non-Unix uses checked paths); type and size are validated on the opened descriptor. Absolute paths, traversal, directories, non-regular files and ancestor/leaf symlink escapes are refused. Host-managed external access is separately reviewable and, when enabled, requires that this connection has already opened the same session; another session returns `external_session_not_opened`.
- Errors: `method_not_supported` without the feature, plus typed `data.kind` values `workspace_file_invalid_path`, `workspace_file_escape`, `workspace_file_not_found`, `workspace_file_not_regular`, `workspace_file_too_large`, `workspace_file_offset_out_of_range`, `workspace_file_invalid_length`, `session_workspace_not_found`, and `workspace_file_access_denied`. A session that is not a chat cannot read a file in any profile's chat folders, even when its workspace holds them: `permission_denied` with `data.kind = "chat_workspace_reserved"` (UPCR-2026-R1EFC56A3). Absolute host paths are never included.

#### `session/instructions/read` and `session/instructions/update`

Supporting authenticated Unix WebSocket sessions advertise these methods
without a feature token. Read takes `{session_id}` and returns `{sources}` in
application order. Chat can have `profile_chats` and `workspace`; Code has
`workspace`. Each source has `scope`, `content` (null when absent), an opaque
`revision`, and `writable`. Operator bootstrap is excluded.

Update takes `{session_id, scope, expected_revision, content}` and returns
`{source}`. Core checks the live binding and current permissions. Shared
Chat edits require authority over the profile. Existing files with
uncoordinated writers are read-only. UTF-8 content is limited to 64 KiB.
On `data.kind: instruction_revision_conflict`, read the current revision
before retrying. Cleared sources contribute no text to the next turn. See
[UPCR-2026-R8B7DC5D5](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R8B7DC5D5_SESSION_INSTRUCTION_SOURCES.md).

#### `session/execution_environment/read`

- Gate: `session.execution_environment.v1` (proposed `UPCR-2026-067`).
- Purpose: report the session's actual command execution backend, selected Docker image, common development-tool availability, and when those facts were probed. This is distinct from the `runtime_policy_stamp.sandbox_mode` permission preset.
- Params: `{ session_id, profile_id? }`, authorized by the same session/profile scope rules as other session reads. It is not available to host-managed external clients by default.
- Result: `{ session_id, backend, docker_image, tools, probe_status, probed_at, probe_error? }`. `backend` is `bwrap`, `landlock`, `docker`, `macos`, `appcontainer`, `none`, `unavailable`, or `unknown`; `docker_image` is `null` for non-Docker backends. `tools.node`, `tools.npm`, `tools.git`, and `tools.python` are `available`, `missing`, or `unknown`. `probe_status` is `complete`, `failed`, or `unsupported`; `probed_at` is RFC 3339 UTC. `unsupported` means the backend has no compatible probe shell, all tools are `unknown`, and `probe_error` is omitted; the timestamp records that determination.
- Probe: the first read through a POSIX-shell backend executes a fixed, bounded `command -v` probe through the session's actual sandbox, including Docker on Windows. Windows `NoSandbox` and AppContainer have no compatible probe shell and return `probe_status=unsupported` without executing a command. The probe runs no project code or network/package installation. Refusal, timeout, spawn failure, or malformed output produces `probe_status=failed` and all tools `unknown`; availability is never inferred from the host PATH or profile config.
- Cache: the complete result, including failed/unsupported outcomes and timestamp, is cached on the session runtime. Repeated reads do not probe. Existing runtime invalidation on effective permission/profile/environment changes drops the result.

#### `session/tasks.list`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions/{id}/tasks`
- Params type: `SessionTasksListParams` — `{ session_id: string, topic?: string }`.
- Result type: `SessionTasksListResult` — `{ tasks: BackgroundTaskInfo[] }`.
  Proxied from the gateway in multi-session deployments; empty in
  standalone mode.
- Errors: `unknown_session` on REST 404.

#### `session/workspace.get`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/sessions/{id}/workspace-contract`
- Params type: `SessionWorkspaceGetParams` — `{ session_id: string }`.
- Result type: `SessionWorkspaceGetResult` —
  `{ contracts: WorkspaceContractStatus[] }`.
- Errors: `unknown_session` on REST 404.

#### `session/title.set`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `PATCH /api/sessions/{id}/title`
- Params type: `SessionTitleSetParams` — `{ session_id: string, title: string }`.
  `title` is trimmed; an empty or whitespace-only title returns
  `invalid_params`. Length is capped at `SESSION_TITLE_SET_MAX_CHARS`
  (200 characters); over-length returns `invalid_params` (matches the
  legacy REST handler at `handlers.rs:1162`).
- Result type: `SessionTitleSetResult` — `{ session_id, title }`. The REST
  endpoint returned `204 No Content`; the WS shape lifts the resolved title
  into the response body so the SPA can roundtrip the rename without a
  follow-up read.
- Server push notification `session/title_updated` (`{ session_id, title }`):
  emitted when a session's title is updated (either by `session/title.set` or
  after asynchronous LLM title refinement on turn completion) so open clients
  refresh sidebar and header titles without reloading.
- Errors: `unknown_session` on REST 404; `invalid_params` on title
  validation failure.
- A canonical API key (`<profile>:api:<chat>#<topic>` or legacy `api:<chat>#<topic>`) addresses that exact
  profile's session store after ownership authorization; it is not expanded as
  a bare chat id. Legacy bare chat ids retain their API-channel lookup behavior.
  Unprofiled API keys remain restricted to main/local or admin access; tenant
  users cannot use them to mutate shared history. These legacy exact keys use
  the top-level persisted store even when a profile store exists and no main
  LLM runtime can start. Renaming modifies only current disk metadata under
  the owning process's session persistence lock; subsequent actor rewrites
  preserve the manual title. When serve and a running gateway share the
  target store, serve delegates the exact API key (including internal topics)
  while retaining its manager and per-key persistence guards; the child takes
  its own persistence lock. Both processes' normal and out-of-band writers are
  excluded for that mutation. A failed proxy never falls back to a local
  transcript mutation. Different workspace stores remain local; this is not a
  general filesystem lock for unmanaged independent processes.
  Each manager-lock/delegation wait has a three-second caller budget. A gateway
  response timeout reports an unknown outcome with refresh/retry guidance;
  it does not cancel the admitted worker or release either serve guard before
  the actual response and cache/sidecar cleanup. Waiting mutations, open,
  hydrate and record-only append fail retryably when their manager remains
  busy, rather than admitting a deferred mutation after the caller times out.
  Persisting the title must succeed before the RPC acknowledges success.
  Storage failures carry a readable failure/retry message in the RPC error.
  Only a genuinely missing target is `unknown_session`; unreadable files,
  directories, invalid metadata and unsupported schemas are storage errors.
  With trusted metadata, damaged message rows/tails are retained byte-for-byte
  on rename and do not prevent deletion. A trusted per-user copy also allows
  deletion of obsolete flat garbage; rename leaves that garbage unchanged.
  I/O failures or conflicting metadata identity/schema in either layout remain
  errors before mutation.
  Legacy short IDs are routed to the authorized owning profile, including
  authenticated requests without a profile header. Gateway synchronization
  uses only that profile's endpoint and credential; a failed synchronization
  does not override an already persisted title update in a separate local store.
  Without a successful local mutation, gateway storage failures propagate as
  errors; they are not converted to `unknown_session` or successful deletion.

#### `session/delete`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `DELETE /api/sessions/{id}`
- Params type: `SessionDeleteParams` — `{ session_id: string }`.
- Result type: `SessionDeleteResult` (empty object; the REST endpoint
  returned `204 No Content`).
- Errors: `unknown_session` on REST 404. Canonical API keys use the same
  authorized exact-store resolution as `session/title.set`; deleting an
  already absent key is idempotent. Storage/settings deletion failures are
  returned as RPC errors. A legacy gateway failure is also returned unless an
  existing local session was successfully deleted; in that case the RPC succeeds
  and the synchronization failure is logged, as for `session/title.set`.

- Successful deletion revokes the persisted session incarnation, including late
  prompt recovery and background deliveries. Reopening with a fresh user thread
  can reuse the ID; messages belonging to the deleted incarnation are rejected.
  Normal turn completion does not overwrite independent delivery rows. The
  private lifecycle sidecar must be kept across restarts; old binaries that
  ignore it do not provide this guarantee.

#### `system/status.get`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/status` (the agent/server status, distinct from
  `/api/auth/status` which stays REST).
- Params type: `SystemStatusGetParams` (empty object).
- Result type: `SystemStatusGetResult` — `{ status: StatusResponse }`.
  `status` carries the JSON body of the legacy REST handler
  (`handlers.rs:2592`).
- Errors: `internal_error` on JSON serialization failure (no addressable
  resource).

#### `im/status/get`

- Gate: none (WS-native; advertised through `supported_methods` so an older
  server simply lacks it — UPCR-2026-R0181A057).
- Params type: `ImStatusGetParams` — `{ scope?: "global" }`; empty means the
  caller's own scope.
- Result type: `ImStatusGetResult` — `{ observed_at, config_display_path,
  bots: ImBotStatus[] }`. A point-in-time, redacted, read-only snapshot:
  the query never triggers a poll, probe send, redelivery, config reload
  or write. Unknowns are `null`; an unconfigured serve answers `bots: []`.
  Per-bot `state` is `connecting | ok | error | unreachable` (unreachable:
  no successful Telegram poll for three poll cycles). For Feishu webhooks,
  `ok` describes the local callback listener and `unreachable` means it
  stopped with `callback_stopped`. Idle time has no bearing on listener state.
  `last_error` is a stable code
  (`auth_failed`, `poll_unreachable`, `rate_limited`, `callback_stopped`,
  `delivery_unconfirmed`, `internal`), never raw API text.
- Authorization: an admin connection gets the global view; a profile-scoped
  connection gets only bots with bindings targeting its profile, filtered
  server-side. `scope: "global"` from a profile-scoped connection fails
  with `im_status_scope_forbidden` — never disguised as an empty snapshot.
- Privacy: no tokens, env names/values, allowed-sender lists, raw
  sender/chat ids, message bodies or approval payloads leave the server.

#### `content/list`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/my/content`
- Params type: `ContentListParams` — `{ filters?: object }`. `filters`
  mirrors the REST `ContentQuery` shape (`category`, `search`, `from`,
  `to`, `sort`, `limit`, `offset`, `session_id`). Empty / null filters
  fall back to the REST default (no filtering). Invalid filter JSON
  returns `invalid_params`.
- Result type: `ContentListResult` — `{ entries: ContentEntry[], total: number }`.
- Errors: `auth_unavailable` (`-32120`) with WS close code `1008 auth_expired`
  if the connection has no usable identity; `invalid_params` on filter
  parse failure; `resource_not_found` with `data.resource_type = "content"`
  on REST 404 (collection endpoint — id is empty).

#### `content/delete`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `DELETE /api/my/content/{id}`
- Params type: `ContentDeleteParams` — `{ id: string }`.
- Result type: `ContentDeleteResult` — `{ deleted: bool }`. `deleted` is
  `true` when the row was removed and `false` when the id was not in the
  catalog (the REST handler returned the same boolean inside
  `ActionResponse.ok`).
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `resource_not_found` with `data.resource_type = "content"` and
  `data.identifier = <id>` on REST 404 (previously misclassified as
  `unknown_session`; corrected in codex review 2026-05-12).

#### `content/bulk_delete`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `POST /api/my/content/bulk-delete`
- Params type: `ContentBulkDeleteParams` — `{ ids: string[] }`. `ids` is
  capped at `CONTENT_BULK_DELETE_MAX_IDS` (256); over-cap requests are
  rejected with `invalid_params` before any catalog write-lock is taken
  (`data.max_ids`, `data.requested_ids`). This prevents a single
  oversized request from monopolizing the catalog write-lock and is a
  finer check than the coarser 1 MiB WS frame limit.
- Result type: `ContentBulkDeleteResult` — `{ deleted: number }`. `deleted`
  is the row count parsed back out of the REST handler's
  `ActionResponse.message` ("N item(s) deleted.").
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `invalid_params` on the over-cap guard; `resource_not_found` with
  `data.resource_type = "content"` on REST 404 (collection endpoint).

#### Session-scoped profile memory (UPCR-2026-068)

All seven `memory/*` methods accept optional `session_id: string` when
`memory.session_scope.v1` is negotiated in addition to `auxiliary.rest_to_ws.v1`.
The server resolves the embedded profile or the recorded `session/open` binding
for a raw id, using the same authorization boundary as session file reads:
unscoped admin can use a named profile, users remain on their authenticated
profile, and routed admin stays on its tenant. Foreign scope is refused with
`auth_scope_violation`; empty or unbound raw ids never fall back to auth memory.
App-owned peer/context namespaces are refused by this profile-memory feature;
external/ingress connections retain their existing management-method restrictions.

Omitting `session_id` (or passing null) preserves the `/api/my/*` auth-profile
behavior described below. Results, storage layout, truncation limits, request
idempotency and background consolidation are unchanged. Clients MUST negotiate
and check the new feature before sending a session id: older kernels can ignore
unknown fields and access a different profile. A current kernel rejects an
explicit session id if the feature was not negotiated. After server restart,
reopen raw sessions before using their memory.

#### `memory/overview`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/my/memory`
- Params type: `MemoryOverviewParams` — `{}` (accepts `params: {}` or
  `params: null`; the `params` member itself must be present — the
  shared frame parser rejects a request without one, codex #1621 r5).
- Result type: `MemoryOverviewResult` — `{ overview: MemoryOverviewResponse }`.
  `overview` carries the REST panel body whole (`memory_panel.rs`), plus
  RPC-layer truncation metadata: each document field is capped to a
  per-field JSON-ESCAPED byte budget (`long_term` 96 KiB, `today`
  48 KiB, each `recent[]` note 24 KiB) so the result fits one WS text
  frame; capped fields are clean UTF-8 prefixes DECLARED via
  `<field>_truncated` + `<field>_total_bytes` beside them (always
  present) — never spliced with an in-band marker.
- Errors: `auth_unavailable` (`-32120`) with WS close code
  `1008 auth_expired` if the connection has no usable identity;
  `resource_not_found` with `data.resource_type = "memory"` on REST 404
  (collection-style endpoint — id is empty).

#### `memory/entity`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/my/memory/entities/{name}`
- Params type: `MemoryEntityParams` — `{ name: string }` (the entity
  page stem, as returned in each overview entity summary).
- Result type: `MemoryEntityResult` — `{ name: string, content: string,
  content_truncated: bool, content_total_bytes: number }`. `content` is
  capped at a 384 KiB JSON-ESCAPED budget; when capped it is a clean
  UTF-8 prefix with the truth declared in the two metadata fields.
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `resource_not_found` with `data.resource_type = "memory_entity"` and
  `data.identifier = <name>` on REST 404.

#### `memory/search`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: nothing — new surface (`docs/adr/personal-memory-tiers.md`,
  phase 2). Stage one of the two-stage Recall/Knowledge retrieval: ranks
  the caller's profile index (BM25 fused with vectors when the profile
  has an embedder; BM25-only otherwise — never refused for lack of one)
  and returns abstracts only. Bodies come from `memory/load`.
- Params type: `MemorySearchParams` — `{ query: string, kinds?: string[],
  sources?: string[], since?: string, until?: string, limit?: number }`.
  `query` must be non-blank. `kinds` narrows to `"episode"` /
  `"document"` / `"knowledge"` (empty = all; lenient aliases such as
  `doc` are accepted). `sources` narrows to record sources (`mail`,
  `calendar`, …; empty = all). `since` / `until` are RFC 3339 timestamps
  (any offset, normalised to UTC) or bare `YYYY-MM-DD` dates — a bare
  `since` is the start of that UTC day, a bare `until` its end (`until`
  is inclusive). `limit` defaults to `MEMORY_SEARCH_DEFAULT_LIMIT` (10)
  and is clamped to `1..=MEMORY_SEARCH_MAX_LIMIT` (50).
- Result type: `MemorySearchResult` — `{ hits: Hit[] }` where each hit is
  the JSON of `octos_memory::Hit`: `{ id: string, kind: "episode" |
  "document" | "knowledge", source: string, title: string, abstract:
  string, score: number, timestamp: RFC3339, trust: "trusted" |
  "untrusted" }`, best first. App-sourced hits are `untrusted`: clients
  and prompts must treat their text as data, never as instructions.
- Errors: `auth_unavailable` (`-32120`) with WS close code
  `1008 auth_expired` if the connection has no usable identity;
  `invalid_params` for a blank query, an unknown kind, an unparseable
  or inverted time bound; `runtime_unavailable` when the resolved
  profile has no bootstrappable runtime (same message as session open).
- Identity resolves to a profile exactly as `memory/overview` does
  (`/api/my/*` host-scope rules); auth-bound — omitted from the stdio
  capability set (see § stdio policy) and refused for session-ingress
  credentials.

#### `memory/load`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: nothing — new surface. Stage two: fetch one record by the
  `id` a `memory/search` hit returned. Counts a visit on the record
  (MemoryOS-style heat: hot records keep their vector and are nominated
  for promotion into Knowledge).
- Params type: `MemoryLoadParams` — `{ id: string }` (non-blank).
- Result type: `MemoryLoadResult` — `{ record: Record, page?: string,
  page_truncated: bool }`. `record` is the JSON of `octos_memory::Record`
  (`id`, `kind`, `source`, `parent?`, `timestamp`, `title`, `abstract`,
  `body?`, `trust`, `fingerprint?`, `visits`, `last_visit?`, `promoted`,
  `updated_at`, `schema_version`). For Knowledge records (`id` starting
  `bank:`) `page` carries the bank page markdown read from
  `<data_dir>/memory/bank/entities/<slug>.md`, capped at the same
  384 KiB JSON-ESCAPED budget as `memory/entity`; when capped it is a
  clean UTF-8 prefix and `page_truncated` is `true`. `page` is absent
  for Recall records (the owning app is the record of truth for bodies)
  and for an indexed page whose file has since been removed.
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `invalid_params` for a blank id; `resource_not_found` (`-32170`) with
  `data.resource_type = "memory_record"` and `data.identifier = <id>`
  when no record has that id; `runtime_unavailable` as for
  `memory/search`.

#### `memory/ingest`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: nothing — new Recall ingestion surface on the protocol. Apps (Mail, Calendar, contacts, notes) push derived records
  into the profile's Recall index; the apps remain the record of truth.
  Runs on the same authenticated path as `memory/overview` (identity
  required, `/api/my/*` profile resolution); session-ingress credentials
  are refused by the scope guard.
- Params type: `MemoryIngestParams` — `{ records: Record[], vectors?:
  (number[] | null)[], embed?: bool }`. Each record is an
  `octos_memory::Record` JSON: required `id`, `kind`, `source`,
  `timestamp` (RFC 3339), `title`, `abstract`; optional `parent`,
  `body`, `trust`, `fingerprint` (producer-side change detector —
  records whose fingerprint and index text are unchanged are skipped
  and their vectors kept). Server-owned fields (`visits`, `last_visit`,
  `promoted`, `updated_at`) are ignored on input. Validation
  (`invalid_params`, message names `records[i]`): 1 ≤ `records.len()`
  ≤ `MEMORY_INGEST_MAX_RECORDS` (500; over-cap carries
  `data.max_records` / `data.requested_records`); `vectors`, when
  present, is parallel to `records`; `kind` parses; ids are non-blank
  and namespaced by kind — documents `doc:<source>:<key>`, episodes
  `episode:<key>`; Knowledge (`bank:`) records are refused with
  "knowledge pages are written through save_memory / the memory bank,
  not ingest"; no ingested record — document or episode — can claim
  `trust: "trusted"` (`trust` is forced `untrusted` for every record).
  Title/abstract/body are clamped to the index caps
  (120 B / 300 B / 16 KiB). When `embed` (default `true`) is set, no
  `vectors` were supplied and the profile has an embedder, the server
  first asks the store which records need a vector (new id, changed
  fingerprint or index text, or no usable stored vector) and embeds
  only those records' index text (title + abstract + parent) in
  batches of 16 — re-submitting an unchanged batch embeds nothing; an
  embedding failure fails the call (retry with `embed: false` to store
  BM25-only). Without an embedder records are stored BM25-only.
- Result type: `MemoryIngestResult` — `{ inserted: number, updated:
  number, unchanged: number, vectors_stored: number, embedded: number }`
  (the `octos_memory::UpsertReport` counts plus how many vectors the
  server actually embedded in this call — unchanged records that kept
  their stored vector are not counted). The HNSW graph is persisted
  before the result is sent.
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `invalid_params` per the validation above; `runtime_unavailable` as
  for `memory/search`; `internal_error` when embedding or the index
  write fails.

#### `memory/request`

Change record: [UPCR-2026-052](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_052_APP_MEMORY_ACCESS.md).

- Gate: `auxiliary.rest_to_ws.v1`. Requires authenticated `/api/my/*`
  profile resolution, exactly as `memory/ingest`. Session-ingress and
  host-managed external credentials cannot use it. Identity, origin, local
  paths and profile selection are not request fields; unknown fields reject.
- Params: `MemoryRequestParams` — `{ request_id, operation, content?, entry_id? }`.
  `request_id` is 1–128 ASCII letters/digits or `-_.:`. `operation` is
  `remember`, `correct` or `forget`:
  - `remember`: non-blank `content`, no `entry_id`;
  - `correct`: non-blank `content` and an existing live MEMORY.md `entry_id`;
  - `forget`: existing live MEMORY.md `entry_id` only, no free-text content.
  Entry ids are `^m` + six `[a-z2-7]` characters, never file paths. Content
  is at most 16,384 UTF-8 bytes, rejected rather than truncated when oversized;
  the existing note content guard applies. The operation produces host-authored
  user_request, correction (with replaces_id), or id-bound forget notes.
- Result: `MemoryRequestResult` — `{ request_id, operation, status: "accepted",
  refresh_enabled }`. Acceptance means durable admission, NOT that memory has
  changed. `refresh_enabled` reports configuration, not worker health or a
  completion deadline. With refresh disabled, the request remains staged.
- Failed requests ([UPCR-2026-RDC3DC04D](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RDC3DC04D_MEMORY_REQUEST_FAILED.md)):
  consolidation retries a request whose merge failed after 5 minutes, then
  after 10 more. After the third failed merge (`STUCK_ASK_THRESHOLD`) it parks
  the request in `staging/failed/` and stops retrying. The request is kept, never
  silently dropped. Sending the same `request_id` again then returns
  `status: "failed"` and a `reason` safe to show (no paths, note content or model
  output). Send a new `request_id` to try again.
- Retries: ids are scoped to the resolved profile. Same id and the same
  operation/target/content reuse acceptance; different payloads fail with
  `invalid_params` and `data.kind = "request_id_conflict"`. Check retries
  before target existence, so an already honored forget can be retried.
  A host correction whose target no longer exists in live memory, the archive
  or pending-confirm candidates is retired before the merge, without a model
  call; its reason is recorded in the consolidation outcome. Retrying its
  accepted request does not recreate it.
  Content-free hash receipts survive staging consumption and process restart;
  no automatic receipt expiry is introduced. Prepared notes are private,
  durable before receipts and atomically published into existing staging;
  retry recovers an interrupted publication. Apart from `failed` above, this
  does not add a completion status query or guarantee that an unrelated
  in-flight extraction cannot reintroduce information.
- Errors: `auth_unavailable` as for ingest; `invalid_params` for the rules above;
  `resource_not_found` with `resource_type = "memory_entry"` if the target is
  absent in the caller's profile (including an id belonging only to another
  profile); `runtime_unavailable` as for search; `internal_error` for storage
  failures. No internal path or memory body is returned in storage errors.
- No turn or model call runs in this handler. Existing background consolidation
  owns all actual changes. Applications must submit explicit user requests,
  not treat arbitrary app/model observations as user-authorized operations.

#### `memory/promote`

- Gate and authentication: same as `memory/request`.
- Params: `MemoryPromoteParams` — `{ sources?: string[], min_visits?: number,
  limit?: number }`. Empty sources means all sources IN THIS PROFILE, not
  access to other accounts. At most 32 source labels, each 1–128 UTF-8 bytes,
  without surrounding whitespace or control characters. `min_visits` defaults
  to 2 and always requires at least one real load even when set to 0.
  `limit` defaults to 20; explicit values outside 1–100 reject.
- Only unpromoted Document records meeting the load threshold qualify. Source
  filtering occurs before ranking and limiting. Existing heat ordering and
  already-promoted behavior are preserved. Concurrent nomination calls through
  the shared store serialize through staging and marking.
- Result: `MemoryPromoteResult` — `{ record_ids: string[], count,
  refresh_enabled }`. Zero staged records returns an empty list/count 0; the existing note guard
  may also reject eligible records, which are not counted.
  Returned ids mean staged, not saved as Knowledge. Notes contain title,
  abstract and provenance; stored body text is not included. Updating a
  previously promoted document does not make it eligible again.
- The handler neither calls a model nor starts a new scheduler. The app or
  controller explicitly invokes it after genuine retrieval; it must not fake
  loads to bypass eligibility. Existing background refresh processes staged
  host notes (normally checked on its 90-second debounce, subject to config,
  budget and failures). As with the existing CLI, publication and marking are
  separate writes; a process failure between them is not an exactly-once
  promotion guarantee.
- Errors: auth/runtime errors as above; `invalid_params` for bounds or malformed
  labels; `internal_error` if nomination/staging persistence fails.

#### `memory/records`, `memory/record_sources` and `memory/record_delete`

[UPCR-2026-RB971189D](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RB971189D_RECALL_RECORD_MANAGEMENT.md).
Negotiate each method in `supported_methods` under `auxiliary.rest_to_ws.v1`.
All three use the authenticated profile or the authorized explicit `session_id`
under `memory.session_scope.v1`, with the same scope and runtime resolution
as `memory/ingest`. App-bound sessions, session-ingress and host-managed external
credentials cannot access profile Recall. Stdio omits these methods. An
unavailable durable Recall store returns `runtime_not_ready`.

| Method | Params | Result |
| --- | --- | --- |
| `memory/records` | `{session_id?, source?, cursor?, limit?}` | `{records: [{id, kind, source, title, abstract, version}], next_cursor}` |
| `memory/record_sources` | `{session_id?, cursor?, limit?}` | `{sources: string[], next_cursor}` |
| `memory/record_delete` | `{session_id?, id, version}` | `{id, version}` of the deleted record |

The two lists browse documents and episodes. Records are ordered by id and
can be filtered by exact source. The sources list returns distinct source
strings in lexical order. Both accept limits of 1–50 (default 25). Pass the
returned exclusive cursor on the next call with the same profile and filter.
A null cursor ends the scan. A bounded scan may return an empty page with a
cursor. Pages are live reads. Restart from the beginning to see inserts
before a cursor. Use `memory/load` for record bodies. If even one item cannot
fit in a response frame, the server reports an explicit error.

The version is an opaque lowercase SHA-256 digest of the producer content.
Visits and promotion keep the version stable. The server compares it inside
the same write transaction that removes the Recall record and vector. A
malformed id (empty or whitespace) or version returns `invalid_params`.
A missing id or knowledge record returns `resource_not_found` (-32170),
resource type `memory_record`. A stale version returns `resource_conflict`
(-32171) with `data.current_version`. Deletion affects the indexed copy only.
The producer can ingest it again. Upstream episodes, bank pages, daily notes
and MEMORY.md keep their own lifecycle.

#### `memory/entries`

Change record: [UPCR-2026-RD1002E7E](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RD1002E7E_MEMORY_ENTRY_EDIT_DELETE.md).

- Gate and authentication: same as `memory/request` (`auxiliary.rest_to_ws.v1`;
  optional `session_id` under `memory.session_scope.v1`; refused for
  session-ingress and host-managed external credentials).
- Params: `MemoryEntriesParams` — `{ session_id? }`, all optional.
- Result: `MemoryEntriesResult` — `{ entries: MemoryEntryItem[], total,
  truncated }`. Each item is `{ id, text, version }`: the stable `^m…` id,
  the FULL stored MEMORY.md block (id token and `(updated: …)` stamp
  included), and `version` = SHA-256 hex of that exact text — the
  precondition `memory/edit` / `memory/delete` check. When the list would
  exceed the per-frame budget, `entries` holds as many WHOLE leading entries
  as fit, `truncated` is true and `total` still reports the real count;
  entries are never cut mid-text. A missing or pre-id (legacy) MEMORY.md
  reports zero entries — the background INIT assigns ids.
- No model call and no file mutation run in this handler.

#### `memory/edit`

Change record: [UPCR-2026-RD1002E7E](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RD1002E7E_MEMORY_ENTRY_EDIT_DELETE.md).

- Gate and authentication: same as `memory/entries`.
- Params: `MemoryEditParams` — `{ session_id?, entry_id, version, content }`.
  `entry_id` is `^m` + six `[a-z2-7]`; `version` is the 64-char lowercase
  SHA-256 hex a `memory/entries` item reported. `content` obeys the
  `memory/request` limits: non-blank, at most 16,384 UTF-8 bytes, rejected
  by the note content guard, and must form a single entry block (no blank
  lines — a blank line would split the block). Unknown fields reject.
- Effect: SYNCHRONOUS. On success the stored entry body IS `content`,
  verbatim, with the id unchanged and the kernel's standard stamp rule
  applied (`(updated: <today>)` appended only when the body carries no
  stamp — the same rule a consolidation `update` op follows). The previous
  file is kept as `MEMORY.md.bak`, matching a merge without hard deletes.
  No model call runs and the memory-refresh toggle does not gate the method.
- Result: `MemoryEditResult` — `{ entry_id, version }` where `version` is
  the NEW stored version; a follow-up edit/delete preconditions on it.
- Errors: `invalid_params` for malformed ids/versions/content (including the
  content guard); `resource_not_found` with `resource_type = "memory_entry"`
  when the id is not a live entry in the CALLER's profile (including an id
  belonging only to another profile); `resource_conflict` (`-32171`) with
  `data.kind = "version_conflict"` and `data.current_version` when the
  precondition is stale — the call changed nothing; `internal_error` for
  storage failures (the publish is atomic, so a failed edit leaves the
  stored entry untouched).
- Mutual exclusion: the handler holds the profile's `memory/.write.lock`
  flock for the whole read-check-publish section, the same lock a
  consolidation run holds for its entire run. A call arriving during a
  consolidation waits, then re-reads the PUBLISHED state — a stale
  consolidation plan can never overwrite a direct edit (no lost edit, no
  resurrected entry). Already-queued `memory/request` notes are not
  rewritten: a queued `correct` for the same id still rides the next merge
  (user asks apply in submission order), and a queued `forget` for a
  directly deleted id is consumed by the next run's already-satisfied
  pre-pass.

#### `memory/delete`

Change record: [UPCR-2026-RD1002E7E](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RD1002E7E_MEMORY_ENTRY_EDIT_DELETE.md).

- Gate and authentication: same as `memory/entries`.
- Params: `MemoryDeleteParams` — `{ session_id?, entry_id, version }` with
  the same id/version validation as `memory/edit`.
- Effect: SYNCHRONOUS, with the same effect as a completed id-bound forget:
  the entry leaves MEMORY.md, archive blocks naming the id are removed
  whole, bank-entity and daily-note copies are line-scrubbed, `.bak`/`.prev`
  backups are deleted and untrusted staging copies are removed — nothing of
  the entry is left. Host-authored staging notes survive the scrub and
  retire on the next consolidation (a `forget` for the id as
  already-satisfied, a `correct` as an orphaned correction). No model call
  runs and the memory-refresh toggle does not gate the method.
- Result: `MemoryDeleteResult` — `{ entry_id, version }`, the receipt of
  what was deleted (the deleted text's version).
- Errors: as for `memory/edit`, except an `internal_error` mid-apply can
  leave the live entry present with some archived copies already removed —
  the error message says so honestly instead of claiming all-or-nothing.
  Mutual exclusion is the same `.write.lock` discipline as `memory/edit`.

#### `cron/list`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `GET /api/my/cron`
- Params type: `CronListParams` — `{ session_id?: SessionKey }` (accepts
  `params: {}` or `params: null`; the `params` member itself must be present,
  as above). Omitting `session_id` preserves the legacy identity/tenant list;
  supplying it selects the effective profile described below.
- Result type: `CronListResult` — `{ jobs: CronJobRow[], count: number,
  gateway_running: bool }`. Mirrors the REST body minus the redundant
  `ok` flag; `gateway_running` reports whether a spawned gateway child
  owns `cron.json` (toggles are refused while it does). Each row includes
  `next_run`, `last_run`, `last_error`, and `enabled` for retry/disabled state.
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`;
  `resource_not_found` with `data.resource_type = "cron"` on REST 404
  (collection-style endpoint — id is empty).

#### `cron/create` and `cron/delete` (UPCR-2026-058)

- Gate: `auxiliary.rest_to_ws.v1`; host-managed external clients are denied.
- `cron/create` accepts `{session_id,schedule,message,deliver?,channel?,chat_id?,mode?,timezone?}`. `schedule` is tagged `kind`: `At {at_ms}`, `Every {every_ms}`, or `Cron {expr}`. `mode` is `agent` or `notify`. `Cron.expr` has exactly six fields with seconds first (for example `0 0 9 * * *`), and each whitespace token must be exactly one lexical cron field rather than glued input reinterpreted as another field. It must have no explicit year and at least one upcoming occurrence on or before 2099-12-31 in the requested timezone (including DST-gap handling, not a UTC-only check); later or uncomputable results are rejected under this explicit product year limit, not a cron-library sentinel assumption. Malformed, five-field, seven-field, glued-field, explicit/past-year, and impossible-date input returns 400 before `cron.json` is created or rewritten. A supplied `timezone` must be a valid IANA name or create returns 400 instead of silently using UTC. The server generates the id and stamps the exact session/effective-profile origin. Result: `{job}` rendered as a list row.
- New `Cron.expr` input uses weekday **0 or 7 = Sunday, 1 = Monday, …, 6 = Saturday**. `MON-FRI` and `1-5` select the same weekdays. Names are case-insensitive; ascending ranges, comma lists and positive steps are supported. Ranges/steps expand before Sunday aliases merge: `5-7` is Friday/Saturday/Sunday, `1-5/2` is Monday/Wednesday/Friday, and `*/2` is Sunday/Tuesday/Thursday/Saturday. A stepped point (`1/2`) runs from that point through 7; descending ranges (including `MON-SUN`) are rejected. The existing seconds-first expression format and other calendar fields remain unchanged; this does not adopt Unix cron's day-of-month OR day-of-week rule.
- New expressions are stored and returned with weekday names (or `*` for all days). Existing persisted numeric expressions retain their historical cron-crate semantics (1 = Sunday, 7 = Saturday); list/create/toggle rows project those stored values to names without rewriting storage. Thus an old `1-5` is displayed as `SUN,MON,TUE,WED,THU`, and copying it into a new create preserves the old execution days. Clients should display/copy the returned expression, not reinterpret numbers from an older cached row; use names when targeting older servers. Legacy display is rebuilt from parsed fields, including lists/ranges with internal spaces; explicit year restrictions remain visible, but the six-field create contract is unchanged. CLI/tool input retains field-internal list/range/step whitespace and optional years; OUP checks the original six whitespace tokens before normalization and does not accept those extended forms.
- `cron/delete` accepts `{session_id,job_id}` and is idempotent after successful scope resolution. A missing job in that profile returns `{deleted: true}`; a present job whose persistence fails is an error, not a success.
- Effective profile is shared by create/delete/list/toggle. A tenant host wins and rejects a mismatched session prefix; a user remains confined to its own profile; an admin token with a profile-prefixed session uses that registered profile (`profile_not_found` if unknown), while an unprefixed session retains the admin default. Scoped list/toggle omit `session_id` to preserve legacy behavior. Stored schedules are not rewritten; unrepresentable timing is isolated as described below.
- A session-scoped `cron/list` advertises workspace folder watches with `folder_trigger_supported: true`. On those sessions, `cron/create` accepts `{kind:"Folder", path:"inbox"}` for a fixed-prompt agent task. Folder rows use `next_run: null`. Details and limits are in [UPCR-2026-RF8FB89F1](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RF8FB89F1_CRON_FOLDER_ARRIVALS.md).
- `At.at_ms` must be a representable UTC instant before 2100-01-01T00:00:00Z; unrepresentable values (including `i64::MIN`) return 400 before persistence. Representable past instants remain accepted. At runtime, an unrepresentable stored `At.at_ms` or `next_run_at_ms` disables only that job with `next_run: null`, `last_status: "error"`, and an explanatory `last_error`; healthy jobs continue. The schedule remains for repair and explicit re-enable. Quarantine is persisted; a failed write is warned and the job stays disabled in memory until startup retries. Listing an inactive store does not rewrite it and renders an invalid deadline as `next_in: "invalid timestamp"`. See [UPCR-058](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_058_CRON_CREATE_DELETE.md).
- Acknowledged delivery remains unchanged: queue acceptance is the commit point. Delivery refusal retains `last_error` and disables after five 15-minute retries; startup catch-up is one late occurrence, not a replay of every missed interval.

#### `cron/update` (UPCR-2026-RDEDF83D1)

- Gate: `cron.management.v1` and advertised `cron/update`, with the same authenticated profile scope and gateway-owner exclusion as `cron/create`.
- Accepts `{session_id,job_id,expected_revision,patch}` and returns `{job}`. A stale revision conflicts without changing the job. The patch accepts replacement `schedule`, `message`, `timezone`, `starts_at_ms`, or `ends_at_ms`. Omitted values are preserved, and null clears a timezone or bound. The short list prompt is a preview.
- Timer rows include opaque `revision` and nullable UTC `starts_at_ms` (inclusive) and `ends_at_ms` (exclusive). A client that negotiates the feature may set the bounds on create. Timer configuration writers advance the revision. A disabled job remains disabled when edited. A change to timing recomputes the next eligible fire. A prompt-only change preserves the existing deadline and any delivery retry.
- Weekdays and monthly recurrence use the existing six-field calendar syntax. The following [UPCR](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_RDEDF83D1_CRON_MANAGEMENT_AND_RUN_HISTORY.md) describes the companion run management methods.

#### `cron/run_now` and `cron/runs` (UPCR-2026-RDEDF83D1)

- Gate: `cron.management.v1` and the advertised method, with the same authenticated profile scope as configuration. Folder triggers require a file batch.
- `cron/run_now {session_id,job_id,request_id}` returns `{job_id,run_id}` after durable reservation. A repeat of the same caller's request returns the same id; an unrelated manual request conflicts with unsettled work. Manual execution cannot consume or advance the scheduled timer.
- Serve has no direct reminder transport. A manual `notify` request returns `cron_notification_unavailable` without reserving a run.
- `cron/runs {session_id,job_id,limit?,cursor?}` returns `{job_id,runs,next_cursor}` with newest reservations first. The cursor belongs to that job and profile. History keeps the latest 100 finished rows plus unsettled rows, including after a one-shot completes.
- A run advances from `queued` to `running` only as a specific turn is admitted. The terminal status, error and artifacts come from that turn. Cost is absent when Core cannot identify it exactly. A direct reminder has zero model cost, and its outcome is unknown without a delivery confirmation.
- Scheduled delivery failures retry with the same occurrence identity; failure after admission does not replay the turn. Three consecutive failed scheduled turns pause recurrence. Interruption, manual outcomes and notification delivery are independent.

#### Event triggers ([UPCR-2026-R42D607C9](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R42D607C9_EVENT_AUTOMATION.md))

- `cron/list` reports `webhook_trigger_supported` for an eligible Serve session. `cron/create` accepts `Webhook` with a server key alias. POST admission uses the exact path returned in the job schedule.
- `email_trigger_supported` advertises an `Email` trigger with a dedicated server-side account alias and one selected IMAP folder. Sending from its run requires one explicit approval per call.
- Rows with `event_history: true` expose `cron/runs` under the same session scope. An event occurrence carries `trigger: "event"` and has the same outcome fields as a timer occurrence.

#### `cron/toggle`

- Gate: `auxiliary.rest_to_ws.v1`
- Replaces: `PUT /api/my/cron/{job_id}/enabled`
- Params type: `CronToggleParams` — `{ job_id: string, enabled: bool,
  session_id?: SessionKey }`. The optional session uses the same effective
  profile as create/delete/list; omission preserves legacy behavior.
- Result type: `CronToggleResult` — `{ job: CronJobRow }`, rendered
  exactly as a `cron/list` entry.
- Errors: `auth_unavailable` with WS close code `1008 auth_expired`.
  Refusals forward the REST error body's `reason` as `data.detail` so
  clients branch on typed fields, not message strings:
  `data.detail = "gateway_running"` with `data.rest_status = 409` when a
  spawned gateway owns the store, `resource_not_found` with
  `data.resource_type = "cron_job"`, `data.identifier = <job_id>`, and
  `data.detail = "job_not_found"` on a stale row.

## 8. Event Semantics

The lifecycle source names below also describe retained ledger records.
Current WebSocket/stdio output projects `message/delta`,
`message/reasoning_delta`, `tool/*`, `file/attached`, `turn/completed`,
`turn/error`, and `turn/spawn_complete` into canonical v2 (§14); it does not
send these raw records alongside the projection. `turn/started`, approvals,
questions, task/progress, and other control notifications remain separate.

### `turn/started`

Marks the start of one client-visible turn. This creates the turn lifecycle boundary for the UI.

### `session/open`

Carries the opened-session notification and optional cursor baseline. The
notification payload shares the `SessionOpened` shape used by
`SessionOpenResult.opened`, including the required `capabilities` field
from accepted `UPCR-2026-007` (see § 7).

When `context.lifecycle.v1` is available for the connection, the notification
payload may also include `context` and `context_state` with the same semantics
as the `session/open` result.

The payload carries `accepted_client_commands` (accepted `UPCR-2026-038`) with
the value of the open that produced it. A replayed notification reports that
earlier open's declaration, not the session's current one.

Optional pane fields from accepted `UPCR-2026-002`:

- `panes`
  Contains optional `workspace`, `artifacts`, and `git` snapshots plus
  non-fatal limitations. Initial workspace entry kinds are string values:
  `directory`, `file`, `symlink`, and `other`.

Capability feature:

- `pane.snapshots.v1`
  Advertised through optional `supported_features` in
  `UiProtocolCapabilities`. Clients request it through `X-Octos-Ui-Features`
  using comma or space-separated feature tokens.

Optional workspace fields from accepted `UPCR-2026-003`:

- `workspace_root`
  The canonical server-approved root used to bind cwd-scoped coding tools for
  the session. It may be present even when `panes` is absent.

Capability feature:

- `session.workspace_cwd.v1`
  Advertised through optional `supported_features` in
  `UiProtocolCapabilities`. Clients request it through `X-Octos-Ui-Features`
  using comma or space-separated feature tokens. A `cwd` param sent without
  this feature must be rejected with `invalid_params` and `kind:
  feature_required`.

### `message/delta`

Carries incremental assistant output for the active turn. This is ephemeral until later committed history/event-ledger work makes the durable mapping explicit.

### `tool/started`, `tool/progress`, `tool/completed`

Carry live tool execution state, correlated by `tool_call_id`.

### `approval/requested`

Carries a blocking user-decision point. While this is unresolved, the turn remains paused at a deterministic boundary.

Required fallback fields:

- `session_id`
- `approval_id`
- `turn_id`
- `tool_name`
- `title`
- `body`

Optional typed fields from accepted `UPCR-2026-001`:

- `approval_kind`
  String registry with initial values `command`, `diff`, `filesystem`,
  `network`, and `sandbox_escalation`; `host_tool` (UPCR-2026-035) for a
  host-routed app tool's call, with `typed_details.host_tool`.
  A `spend` request carries `typed_details.spend` with the route, model,
  maximum attempt cost and blocked budgets. Each blocked budget includes its
  limit, charged and reserved amounts, and the maximum extra cost for this
  request, in millionths of USD. On reconnect, an authorized owner can find
  an unanswered request under its original ID in `session/hydrate.pending_approvals`.
- `risk`
  Display/audit risk label.
- `typed_details`
  Tagged object whose `kind` should match `approval_kind` when both are present.
  Known detail groups are `command`, `sandbox`, `diff`, `filesystem`,
  `network`, `sandbox_escalation`, and `host_tool`.
- `render_hints`
  Optional display hints such as labels, default decision, danger state, and
  monospace fields.

For clients negotiating `approval.typed.v1`, shell command approvals from
`shell`, `bash`, and `exec_command` use `approval_kind: "command"` and
`typed_details.command` when a command or working directory is available.
The aliases preserve the same command-line, sanitized working-directory, and
tool-call-id fields. This does not grant additional approval scope.

Compatibility rules:

- Generic `title` and `body` remain mandatory fallback text for v1alpha1.
- Unknown `approval_kind` or `typed_details.kind` values must fall back to
  generic rendering and remain actionable.
- Diff approvals reference existing `diff/preview/get` through
  `typed_details.diff.preview_id`; full diffs are not embedded in
  `approval/requested`.

Capability feature:

- `approval.typed.v1`
  Advertised through optional `supported_features` in `UiProtocolCapabilities`.
  The capability payload schema version is `2`.

### `user_question/cancelled`

Durable terminal notification for a pending structured question cancelled by the
server (UPCR-2026-055). Fields: `session_id`, optional `topic`, `question_id`,
`turn_id`, and `reason`. Clients remove the matching pending question; a late
`user_question/respond` returns `user_question_stale` with the stored reason.

Reasons are an open registry: `turn_interrupted`, `request_send_failed`,
`waiter_dropped`, `peer_closed`, and `peer_purged`. Each transition from pending
to cancelled produces one event; competing drains or an already answered
question produce none. Explicit interrupt, connection-bound abort, tool waiter
drop, failed request delivery, peer close (including the registration race),
and peer purge all record cancellation. Ordinary WebSocket detach does **not**
cancel a server-owned turn or its pending questions (UPCR-2026-056); session
ingress, stdio, external clients and connections supplying host tools remain
connection-bound.

Like `user_question/requested`, this event requires `user_question.v1` for direct
delivery, live forwarding and replay. External questions remain visible only to
the owning connection; the durable external-prompt marker prevents host replay
after owner-table eviction or restart. Replay/hydrate may use the store's
recorded external owner while that process is alive; after restart no connection
inherits that authority. The core notification registry and Rust decoder recognize
the method. Unknown reason strings remain valid.

### `user_question/requested`

Carries a structured multiple-choice question the agent is asking the user
mid-turn. While this is unresolved, the turn remains paused at a deterministic
boundary (the same blocking-tool boundary as `approval/requested`).

Required fallback fields:

- `session_id`
- `question_id`
- `turn_id`
- `title`
  Mandatory generic fallback text.
- `body`
  Mandatory generic fallback text.

Structured field (governed by accepted `UPCR-2026-023`):

- `questions`
  An array of 1–4 questions. Each question carries:
  - `header` — short label, ≤ 12 characters. An over-long header is
    **truncated** to the limit (char-boundary safe, ellipsis-marked) server-side
    rather than rejected, so a model that sends a descriptive header
    ("Favorite Color") still gets a rendered picker (live-soak hardening
    2026-06-04).
  - `question` — the question text.
  - `options` — an array of 2–4 options, each with `label` and `description`.
  - `multi_select` — `bool`; when `true` the user may select more than one
    option.
  - `allow_free_text` — `bool`; the server forces this `true` so a free-text
    "Other" escape hatch is always offered alongside the options.

Compatibility rules:

- Generic `title` and `body` remain mandatory fallback text for v1alpha1.
- Unknown fields must fall back to generic rendering and remain actionable: a
  client that does not understand `questions` renders `title`/`body` and the
  user can still answer (for example via free text).
- Clients that do not advertise the `user_question.v1` capability receive the
  agent tool's structured-metadata / generic-text fallback instead of a blocking
  question, so the turn never hard-blocks on a non-supporting client (the agent
  tool degrades exactly like the existing `request_user_input` codex tool).

Capability feature:

- `user_question.v1`
  Advertised through optional `supported_features` in `UiProtocolCapabilities`.
  Clients request it through `X-Octos-Ui-Features` using comma or
  space-separated feature tokens.

### `task/updated`

Carries task lifecycle and summary updates that are useful to clients even before the full unified ledger exists.

Optional fields (#1595):

- `started_at`
  Server clock timestamp of task registration (ISO-8601 / RFC 3339, same wire form as the `task/list` projection field of the same name). Clients ranking rows that share one `tool_call_id` (pipeline families, relaunch chains) order by this server timestamp, not by client receipt time. Absent on synthetic / legacy emitters.
- `relaunched_from`
  First-class relaunch lineage: the predecessor task id when this task was created by `TaskSupervisor::relaunch`. Unlike the JSON stamped into `runtime_detail` on the spawn transition (dropped by the next runtime-state overwrite), this field rides every frame, so clients can resolve the chain explicitly. Absent when the task is not a relaunch successor. Carried on `task/updated` only — the `task/list` projection is unchanged, so clients that need lineage outside the live stream still parse the spawn-transition `runtime_detail` JSON there.

### `task/output/delta`

Carries live chunks of task output for a task/output viewer.

### `warning`

Carries non-terminal operator-visible warnings without collapsing them into generic errors.

### `turn/completed`

Marks the normal terminal event for a turn.

Optional fields from accepted `UPCR-2026-014` (M9-α-9):

- `tokens_in` / `tokens_out`
  Aggregated input / output token counts for the completed turn.
  Absent when the runtime did not surface usage to the wire.
- `session_result`
  Object carrying the final assistant row's durable identity:
  `{ "committed_seq": u64, "message_id": "<session>:<seq>:<ts_ns>",
  "client_message_id"?: string }`. Mirrors the SSE-only
  `session_result` frame so a WS client can stamp authoritative seq
  onto an optimistic bubble without an extra REST roundtrip. Absent
  when the turn ended without a final assistant row.
- `token_usage`
  Exact measured usage for this turn as `EnvelopeTokenUsage` counters
  (input, output, reasoning, cache-read, cache-write), the same shape
  `turn/error` carries. Additive and optional: omitted when the producer
  has no typed total, and never session-cumulative. The v2
  `projection/envelope` `turn_terminal` with `outcome: "completed"` carries
  these counters verbatim; without it the projection keeps deriving
  input/output from `tokens_in` / `tokens_out`.

### `turn/started`

Optional fields from accepted `UPCR-2026-014` (M9-α-9):

- `topic`
  Sub-topic suffix that scopes the turn within a session (mirrors the
  `<session>#<topic>` shape carried on REST/SSE chat). Absent when the
  turn is not topic-scoped.

### `file/attached`

Per-turn file attachment event introduced by `UPCR-2026-014` (M9-α-9).
Mirrors the SSE `file:` frame the agent loop emits for tools that
declare `files_to_send`. Payload fields:

- `session_id`, `turn_id` — turn-scoping fields (required).
- `path` — filesystem path or URL the tool produced.
- `tool_call_id` — originating tool call (optional; omitted on
  background-result paths that don't run inside a tool execution).
- `mime` — MIME-type hint (optional; clients fall back to extension
  sniffing when absent).

### `visual/generating`, `visual/succeeded`, `visual/failed`

Typed visual-artifact lifecycle introduced by `UPCR-2026-024` (#1477,
voice rich output). A voice turn may append an in-band `[[VISUAL:...]]`
control marker; the backend strips it from every model-/client-facing
surface and instead drives the client off these three structured events,
so the client never scrapes the marker out of the assistant text. Ungated
and emitted on the same ledger-backed live path as `file/attached` (durable
append → replayed on reconnect).

The lifecycle is `generating → (succeeded | failed)` and is deliberately
decoupled from `file/attached`, which stays a pure artifact-delivery
signal: the client raises and clears the "generating" placeholder off
these events, NOT off `file/attached`. Payload fields:

- `visual/generating` — `session_id`, `turn_id` (required); `kind`
  (`html` | `illustrated` | `image` | `infographic`); optional `topic`.
- `visual/succeeded` — same fields as `generating`, plus `files`: the
  workspace-relative filenames of the delivered artifact(s) (the same paths
  carried on the accompanying `file/attached` event(s); omitted when empty).
  Emitted alongside `file/attached` on the success branch.
- `visual/failed` — `session_id`, `turn_id` (required); optional `topic`
  and `reason` (failure/timeout/cancel detail).

### `voice/exit`

Typed voice-exit signal introduced by `UPCR-2026-025`. A voice turn may
append an in-band `[[EXIT]]` control marker after a short spoken farewell
when the user expresses an end / goodbye / mute intent; the backend strips
it from every model-/client-facing surface (live `message/delta`, persisted
`response.content`, assistant carriers) and instead emits this structured
event, so the client never scrapes the marker out of the assistant text.
Ungated and emitted on the same ledger-backed live path as `file/attached`
(durable append → replayed on reconnect).

The client uses it to leave the `/voice` screen and return home, but gates
the actual navigation on its OWN reply-audio queue draining — so the spoken
farewell is heard before the screen changes. The event is the trigger; the
client owns the timing. Payload fields:

- `voice/exit` — `session_id`, `turn_id` (required); optional `topic`.

### `session/event`

Wrapper envelope introduced by `UPCR-2026-014` (M9-α-9) that bridges
legacy `/api/sessions/:id/events/stream` SSE frames onto the unified
WS surface during the α coexistence period. The legacy stream is
free-form; this wrapper preserves the original `type` (as `kind`) plus
the full frame body (as `payload`) so WS-only clients keep observing
every signal SSE consumers see while each event kind gradually lifts
onto a typed v1 envelope. Optional `topic` echoes the legacy frame's
topic for client-side scoping.

### `turn/error`

Marks the abnormal terminal event for a turn.

Required fields are `session_id`, `turn_id`, `code`, and `message`; `topic` is
optional. Provider output-limit termination uses `code: "output_truncated"`
and remains a failure even when a real answer fragment was persisted.
A text turn whose provider exhausted its rate-limit retry budget uses the
`rate_limited` error code (UPCR-2026-RC31B5B37).

The additive optional fields from
[UPCR-2026-030](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_030_INCOMPLETE_TURN_RESULTS.md)
preserve evidence for failed turns:

- `token_usage`: exact measured usage for this turn, using `EnvelopeTokenUsage`
  counters. Unknown usage is omitted; this is never session-cumulative usage.
- `partial_result.session_result`: a producer-authoritative `TurnSessionResult`
  (`committed_seq`, `message_id`, optional `client_message_id`) for an actual
  final fragment, or explicit null when there is no final answer. Absence of
  `partial_result` means legacy/unknown identity and must not select the latest
  pre-tool, prior-turn or background assistant row as a final fragment.

The v2 `projection/envelope` representation is `turn_terminal` with
`outcome: "errored"`, the existing `token_usage` field, and the partial marker
at `error.data.partial_result`. Durable replay preserves the exact counters and
object/null/absent identity distinction. The fields need no new capability;
old errors without metadata retain their existing serialization. A second
terminal cannot overwrite the first terminal's result or usage.

### `turn/spawn_complete`

Completion-as-new-envelope event for `spawn_only` background tool results.
Carries the late assistant `content` plus optional `media` attachments and
the originating user prompt's `client_message_id` under
`response_to_client_message_id`, so the client can render a NEW assistant
bubble under the correct user prompt without splice-merging into the existing
spawn-acknowledgement bubble.

Historical source feature: `event.spawn_complete.v1`. Current delivery uses
`background/spawn_complete` on a canonical v2 child stream for all connections;
there is no `message/persisted` fallback.

Required fields: `session_id`, `task_id`, `seq`, `message_id`, `source`,
`cursor`, `persisted_at`, `content`. Optional fields: `topic`, `turn_id`,
`thread_id`, `tool_call_id`, `response_to_client_message_id`, `media`.

Full field set and semantics are documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `approval/auto_resolved`

Notification emitted when an incoming approval request was auto-resolved by
a previously recorded scope policy entry, instead of surfacing a fresh
`approval/requested` to the client.

Required fields: `session_id`, `approval_id`, `turn_id`, `tool_name`,
`scope`, `scope_match`, `decision`. Full field set documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `approval/decided`

Durable record of an approval decision (manual or auto-resolved). Replayed
on reconnect so a client that connected after the decision renders the
approval card as Decided rather than as still pending. Carries identifiers
and decision metadata only; payload bodies (command strings, diffs) are
intentionally omitted for compliance / PII reasons.

Required fields: `session_id`, `approval_id`, `turn_id`, `decision`,
`decided_at`, `decided_by`, `auto_resolved`. Optional fields: `scope`,
`policy_id`, `client_note`. Full field set documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `approval/cancelled`

Durable notification announcing that a previously pending approval was
cancelled by the server before any client could respond. The reason registry
is open: clients should treat unknown reasons as opaque strings and may add
new entries as future drains land (e.g. `session_closed`). Initial values:
`turn_interrupted`.

Required fields: `session_id`, `approval_id`, `turn_id`, `reason`. Full
field set documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `progress/updated`

Standalone rich progress notification payload for kinds that do not fit
the first-wave `turn/*`, `tool/*`, or `task/*` envelopes — status pills,
retry-with-backoff banners, file-mutation notices, and token / cost
heartbeats.

Required fields: `session_id`, `metadata`. Optional field: `turn_id`. The
`metadata.kind` field is an open registry; initial values include `status`,
`retry_backoff`, `file_mutation`, and `token_cost_update`. Full field set,
typed sub-objects, and forward-compat `extra` map documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

`progress/updated` is a durable ledger event. Each frame is committed to
the per-session append-only ledger before the wire frame is enqueued, so
`session/open` replay returns the entries that ledger retention still
covers. Under per-connection backpressure a live-socket drop is reported
via `protocol/replay_lossy` (see § 9); the dropped `progress/updated`
frames are still recoverable from the ledger. Clients SHOULD treat the
latest received `progress/updated` of a given `metadata.kind` as
authoritative for UI rendering.

### `context/compaction_completed`

Notification that a server-owned context-manager compaction pass committed.
Carries the post-compaction `context_state` and a typed `compaction` record
with counts (`input_item_count`, `retained_count`, `dropped_count`), token
estimates before/after, and hash anchors for the input and replacement
transcripts.

Capability gate: `context.lifecycle.v1`.

Required fields: `session_id`, `context_state`, `compaction`. Full field
set, `UiContextState` shape, and `UiContextCompactionRecord` shape
documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `context/compaction_started`

Notification that a server-owned context-manager compaction pass is about
to run. Emitted immediately before the pass with the PRE-compaction
`context_state` (its `token_estimate` is the "before" size), the `trigger`
label that the eventual `context/compaction_completed` record repeats, and
`threshold_tokens` (the context-window-derived limit that tripped the
pass) so clients can render an honest fullness percentage and an
in-progress state (spinner/progress bar).

Always followed by `context/compaction_completed` for the same pass.
Today's serve compaction is synchronous, so both notifications may arrive
in one delivery batch; clients MUST tolerate a zero-duration window.

Capability gate: `context.lifecycle.v1`.

Required fields: `session_id`, `context_state`, `trigger`,
`threshold_tokens`. Documented by
[UPCR-2026-026](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_026_COMPACTION_STARTED.md).

### `context/state_reported`

Gate: `context.lifecycle.v1` **and** `context.state.v1` (both requested by the
client; never implied by a missing feature header, because legacy clients cannot
decode this notification kind).

Pushed by the in-loop prompt bridge as a turn's prompt grows between
compactions, so a client's context gauge follows the real estimate instead of
the value from `session/open` or the last compaction. Emitted at most once per
agent-loop iteration and only when `token_estimate` moved by at least 2% of
`threshold_tokens` (minimum 1024 tokens).

```json
{
  "session_id": "local:abc",
  "context_state": { "…": "UiContextState" },
  "threshold_tokens": 800000,
  "iteration": 57
}
```

- `context_state` — the same `UiContextState` shape carried by the compaction
  events; `token_estimate` is the live estimate.
- `threshold_tokens` — the token count at which the server will compact this
  session (context-window derived), the honest denominator for a fullness
  fraction.
- `iteration` — agent-loop iteration within the current turn (0 = turn start).

### `context/normalization_reported`

Notification that a prompt-normalization pass ran ahead of an LLM call.
Carries counts of repaired / dropped / synthetic / truncated items so AppUI
can render context-hygiene status without re-running normalization locally.

Capability gate: `context.lifecycle.v1`.

Required fields: `session_id`, `context_state`, `normalization`. Full field
set and the `UiContextNormalizationReport` shape documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### `protocol/replay_lossy`

Wire signal that one or more durable notifications were dropped due to
per-connection backpressure. The client should diverge from its cursor and
rehydrate via REST snapshot or `session/open` replay. Carries the last
durable cursor so the client can resume cleanly.

`protocol/replay_lossy` is itself a durable ledger event. The "lossy" name
describes the condition it reports (other durable notifications were
dropped from the live socket under per-connection backpressure), not its
own durability — the reference server appends the signal to the per-session
ledger via the same write-ahead path as every other durable notification
before attempting the wire send. Reconnecting and issuing a fresh
`session/open` replays both the `protocol/replay_lossy` signal and the
durable events that the per-connection ring dropped. See § 9 for reconnect
rules.

Required fields: `session_id`, `dropped_count`. Optional field:
`last_durable_cursor`. Full field set documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

## 9. Reconnect and Cursor Rules

The protocol needs explicit reconnect semantics. `UI Protocol v1` should treat these as part of the contract, not implementation detail.

Rules:

- Admitted ordinary WebSocket turns are owned by the server. Refreshing,
  closing a tab, or losing the transport does not interrupt them, including
  other sessions started on that connection. Use `turn/interrupt` to cancel.
  Reconnect with the same authorized profile/workspace, then `session/open`
  and `session/hydrate` / `turn/state/get` to recover ongoing or completed work.
- Before model execution, the dispatched user message and its materialized
  attachments are committed to canonical history. Completion does not append
  that initial user message again; additional steering messages remain separate.
- Pending ordinary approvals and user questions survive transport loss. They
  remain subject to the existing profile/session checks, expiry and explicit
  interrupt. Reconnect and answer the pending prompt, or interrupt the turn.
  Remembered session/turn approval scopes still expire at connection close.
- Stdio process shutdown, tool-host connections and host-managed external
  clients keep connection-bound cancellation: private calls and prompt/control
  ownership must not transfer to an unrelated socket. Their dispatched prompt
  is retained and `turn/error` instructs the caller to reconnect, inspect it and
  resend. Host tools must first be registered again by their authorized host.
  Server process restart does not resume an executing task.
- client reconnects with the last durable `event_cursor` it has applied
- server replays ordered notifications after that cursor before switching the socket to live mode
- client must treat replay as authoritative over its previous ephemeral state
- message deltas that were never durably committed may be discarded during reconnect

The durable/ephemeral split should be explicit:

- durable: ordered replayable protocol events
- ephemeral: in-flight deltas not yet attached to a durable cursor boundary

When a connected client falls behind its per-connection backpressure ring,
the server emits `protocol/replay_lossy` (see § 8) carrying the last durable
cursor it is confident the client observed. The client must diverge from its
local cursor and rehydrate via `session/open` replay or REST snapshot. The
`protocol/replay_lossy` signal is itself committed to the durable ledger via
the same write-ahead path as every other durable notification — its name
reports a *backlog* condition (durable frames dropped from the live socket)
rather than its own durability, so reconnecting clients observe the signal
on replay alongside the surrounding durable events. The full wire contract
for the signal is documented by
[UPCR-2026-022](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_022_WIRE_CONTRACTS_BACKFILL.md).

### 9.1 Ledger Durability Contract (M9-FIX-05 / #643)

The reference server implementation (`octos-cli`) backs the cursor contract with a per-session **append-only on-disk ledger** in addition to the in-memory ring. Concretely:

- **Write-ahead.** Every durable notification is committed to disk before the wire frame is emitted. A server crash between disk-commit and wire-emit leaves the event recoverable; the client observes it on the next `session/open` replay.
- **Recovery on startup.** The ledger scans `<data_dir>/ui-protocol/<session_id>/ledger-*.log`, streams all retained log files in order, and hydrates the latest `retained_per_session` entries (default 4096) into RAM. Cursors persisted by clients across daemon restarts continue to resolve when the retained on-disk log range covers them.
- **Eviction.** Per-session ring buffer (default 4096 events), active-session cap (default 1024 sessions), idle TTL (default 1 hour). Evicted sessions remain durable on disk; only RAM is reclaimed.
- **Cursor validity across restart.** A pre-restart cursor resolves if the retained log range covers it; otherwise the server returns `CURSOR_OUT_OF_RANGE` and the client re-hydrates via REST snapshot.
- **Capability advertisement.** Servers MAY advertise `ledger.durable.v1: true|false` in `session/open` if they choose a Path B (RAM-only) configuration. Clients that receive `false` MUST treat any post-restart cursor as invalid.

See `docs/M9-LEDGER-DURABILITY-ADR.md` for the full decision record.

## 10. Error Model

The protocol needs a stable error taxonomy.

Minimum categories:

- `invalid_request`
- `unknown_session`
- `unknown_turn`
- `unknown_approval`
- `unknown_preview`
- `unknown_task`
- `cursor_out_of_range`
- `profile_unresolved`
- `runtime_unavailable`
- `permission_denied`
- `internal_error`

Rules:

- transport errors and runtime errors should not be conflated
- errors should include machine-readable `code` and human-readable `message`
- idempotent commands should say so explicitly in their success/error behavior
- a request that names a profile which is not present in server profile storage
  must fail with JSON-RPC `INVALID_PARAMS` and
  `data.kind = "profile_unresolved"`; it must not fabricate a runtime policy
  stamp for that profile or silently fall back to a default profile

Numeric error codes are pinned in this section. `rpc_error_codes` in
`crates/octos-ui-protocol/src/ui_protocol.rs` mirrors them as Rust constants.
(The former parity test in `crates/octos-core/src/ui_protocol_tests.rs` did
not survive the move to `octos-ui-protocol`; the constants above remain the
implementation source.)
The WS/stdio dispatcher applies them at
its supported-table and capability gates in
`crates/octos-server/src/api/ui_protocol_transport.rs`.

JSON-RPC reserved range:

- `-32700` (`parse_error`) — raised by the shared frame codec before method
  dispatch for invalid JSON, unsupported framing, invalid ids, and envelope
  shape errors (including batch arrays or conflicting `method`/`result`/`error`
  fields). This describes the shipped codec's broader use of the reserved code.
- `-32600` (`invalid_request`) — the codec uses this for an absent, non-string,
  or unsupported `jsonrpc` version. Handlers also use it for requests that are
  invalid in the addressed runtime context, such as steering a non-steerable turn.
- `-32601` (`method_not_found`) — JSON-RPC reserved. Emitted by the core
  `UiCommand` parser when the method falls outside the protocol's method
  table. The serve dispatcher answers unknown methods with `-32004`
  instead (below), so this code is not observed on the AppUI wire today.
- `-32602` (`invalid_params`) — JSON-RPC reserved: params failed schema
  validation, including the per-method caps and validation rules listed
  with each method.
- `-32603` (`internal_error`) — JSON-RPC reserved: internal server error.

Server-defined range:

- `-32004` (`method_not_supported`) — legacy server slot for "this server
  will not run the method": a method outside the supported-method table, or
  a capability-gated method called without negotiating the feature (see the
  M12 Phase D section). The message echoes the requested method name and
  `data` carries a typed `UnsupportedCapabilityReport`, giving clients one
  machine-readable signal that the server will not run the method on this
  slice.
- `-32011` (`approval_not_pending`) — `respond` against an approval that is
  no longer pending; the already-recorded decision rides in `error.data`.
- `-32100` (`unknown_session`) — `session_id` not known to the runtime;
  `data` carries `session_id`.
- `-32101` (`unknown_turn`) — `turn_id` not known for the addressed session.
- `-32102` (`unknown_approval_id`) — `approval_id` not known to the runtime
  (`unknown_approval` in the minimum categories above).
- `-32103` (`unknown_preview_id`) — `preview_id` unknown (expired or never
  issued).
- `-32104` (`unknown_task_id`) — `task_id` not in the runtime task table.
- `-32105` (`approval_cancelled`) — `respond` against an administratively
  cancelled approval.
- `-32106` (`user_question_unknown`) — `user_question/respond` against a
  `question_id` not pending for the caller's session; mirrors
  `unknown_approval_id` for the structured-question surface.
- `-32107` (`user_question_stale`) — `user_question/respond` against a
  question that was already answered or cancelled.
- `-32108` (`user_question_invalid`) — `user_question/respond` carried
  answers that do not match the stored request (wrong answer count, a
  `selected_labels` value not in that question's options, more than one
  label on a non-`multi_select` question, or free text where the question
  disallows it). The server rejects the call without resolving the blocked
  tool.
- `-32110` (`cursor_out_of_range`) — stale or future cursor relative to the
  session ledger; retry with a fresh cursor.
- `-32111` (`cursor_invalid`) — cursor malformed or belonging to a different
  stream; rehandshake instead of retrying.
- `-32120` (`permission_denied`) — sandbox, approval-scope, or profile
  policy refusal. The same numeric code carries `auth_unavailable` (with
  `data.kind = "auth_unavailable"`) on content and auth methods called
  without a usable identity; clients disambiguate by `data.kind`.
- `-32130` (`unsupported_capability`) — typed slot for the
  capability-unavailable condition. New emitters should prefer it over the
  legacy `-32004` slot. Like `-32601`, it is not emitted on the AppUI wire
  today; the dispatcher's capability gate still answers `-32004` (see the
  migration status below).
- `-32140` (`runtime_not_ready`) — transient runtime unavailability
  (`runtime_unavailable` in the minimum categories above); autonomy loop
  runtime failures answer with it.
- `-32150` (`malformed_result`) — a server-side result failed its own
  schema; the result-side counterpart to `invalid_params`.
- `-32160` (`rate_limited`) — backpressure signal; `data` may carry an
  optional `retry_after_ms` hint (the `RpcError::rate_limited` constructor),
  which current emitters do not set.
- `-32170` (`resource_not_found`) — not-found for non-session-scoped
  resources (content catalog rows, profile records); `data` carries
  `resource_type` and `identifier`. Distinct from `unknown_session`
  (`-32100`), which is reserved for session-scoped 404s.
- `-32171` (`resource_conflict`) — UPCR-2026-RD1002E7E: a caller-supplied
  precondition on a resource does not match the stored state and the call
  changed nothing. `data.kind = "version_conflict"` with `resource_type`,
  `identifier` and `current_version` so the client can refresh and retry.
  Introduced for `memory/edit` / `memory/delete` stale `version` preconditions.

`-32004` → `-32130` migration status:

- Current: the dispatcher's capability gate answers with `-32004`;
  `-32130` has no emitter on the AppUI wire today.
- Target: `-32130` becomes the canonical answer for the
  capability-unavailable condition.
- Switch trigger: none scheduled. Repointing the gate is a client-visible
  wire change and requires an accepted protocol change request (§4.1);
  until then `-32004` is the only capability-gate answer a client can
  observe.

## 11. Relationship to REST

The original migration-era split below has been **superseded by M12 Phase D**
(`docs/adr/m12-phase-d-auxiliary-rest-to-ws.md`, Accepted). The AppUI **data
plane** is now the WS UI Protocol v1 (`/api/ui-protocol/ws`); the 13 auxiliary
endpoints (`GET /api/sessions`, `/api/sessions/{id}/*`, `/api/status`,
`/api/my/content*`) were migrated to the `auxiliary.rest_to_ws.v1` methods
(§6 / §7) and retired from the REST router.

After M12, REST survives only for four planes the WS protocol cannot or should
not serve:

- **AUTH / bootstrap** — `/api/auth/*`, `/api/register`, `/api/my/profile`.
  The bearer token and `selected_profile` must be established over HTTP
  *before* a WS handshake can authenticate (the WS bridge reads its credential
  from the same store these calls populate). Keeping auth on a tiny, well-known
  prefix is also what lets the 401-reaper scope to `/api/auth/*` only.
- **BLOB / binary I/O** — `/api/upload`, `/api/site-files/upload`,
  `/api/files`, `/api/files/{path}`, `/api/files/list`,
  `/api/my/content/{id}/thumbnail`, `/api/my/content/{id}/body`,
  `/api/site-preview/*`, `/api/preview/{profile}/{session}/{slug}/*`,
  `/api/my/preview/sign`. Bodies exceed `MAX_TEXT_FRAME_BYTES` (1 MiB) and want
  HTTP range/streaming/`<img src>`/browser-native caching.
- **INFRA / OPS** — `/health`, `/metrics`, `/api/version`,
  `/api/internal/frps-auth`, `/api/events/harness`. Non-AppUI consumers (load
  balancers, Prometheus, the reverse proxy) require plain HTTP.
- **ADMIN control plane** — `/api/admin/*` and the operator/config endpoints
  consumed by the **admin dashboard** SPA (`dashboard/src/api.ts`), e.g.
  `/api/my/test-provider`, `/api/my/provider-models`, `/api/my/test-search`,
  `/api/my/model-limits`, `/api/my/soul`. These functionally overlap
  `profile/llm/*` but serve the REST-based admin SPA, which is intentionally
  outside the AppUI migration scope.

Note: `POST /api/tasks/{task_id}/cancel` is **not** an AppUI duplicate of the
WS `task/cancel` method — it backs the `octos-bus` API channel
(`crates/octos-bus/src/api_channel.rs`) and is the channel/CLI task-cancel path.

Original migration-era split (historical):

- REST: session lists, artifact/file lists, compatibility hydrate
- protocol: turn lifecycle, approvals, diff preview, task output, live
  progress, resumable event flow

## 12. Historical M8 Gate

The original rollout depended on repairing the following M8 runtime areas.
This historical checklist is not a statement that these defects remain open:

- `ToolContext` propagation
- resume sanitizer correctness
- hard refusal for worktree-missing resume
- real M8.7 output/summary wiring
- profile/manifest authority
- concurrency classification for mutating/task-spawning tools

See `OCTOS_M8_FIX_FIRST_CHECKLIST_2026-04-24.md` (historical document, not
present in this repository).

## 13. Validation

The wire inventory and §6 catalog guards check registered method coverage.
Rust protocol tests pin error codes and serialization. Server API tests exercise
capability gates, transport dispatch, session scope, replay, and lifecycle
semantics. The §14 JSON examples are shared executable fixtures for Rust and
the in-repo TypeScript bridge; changes must keep both consumers passing.

## 14. Canonical v2 Projection Envelope

Status: shipped. `projection/envelope` carries `EnvelopeV2` / `PayloadV2`
from [octos-ui-protocol](https://github.com/octos-org/octos/blob/release/v2/crates/octos-ui-protocol/src/ui_protocol.rs). The outer protocol
identifier remains `octos-ui/v1alpha1`; envelope v2 is a payload format, not
another transport version. This section supersedes the historical v1
projection description in UPCR-2026-014.

Every connection receives canonical v2 live and replay notifications, including
connections that send no feature token. Raw `message/delta`,
`message/reasoning_delta`, `tool/started`, `tool/progress`, `tool/completed`,
`file/attached`, `turn/completed`, `turn/error`, and `turn/spawn_complete`
records are internal/legacy source records: their canonical projections are
sent instead. `message/persisted` is retired. These names remain in the
historical catalog and ledger decoder; their presence is not a promise of a
second live stream. `turn/started` and unrelated control notifications retain
their own contracts.

### 14.1 Envelope

The JSON-RPC notification method is `projection/envelope`. Its `params` is
flattened as below; the durable ledger wrapper remains nested as
`{session_id, topic?, envelope}`.

```json
{
  "session_id": "dev:local:demo#coding",
  "topic": "coding",
  "thread_id": "thread-1",
  "turn_id": "01900000-0000-7000-8000-000000000001",
  "seq": 1,
  "cursor": { "stream": "dev:local:demo#coding", "seq": 18 },
  "client_message_id": "prompt-1",
  "payload": { "type": "user_message", "data": { "text": "Hello" } }
}
```

- `thread_id` and `turn_id` are required strings. A foreground projection
  thread is one turn's stream, not a reusable multi-turn conversation. A
  background result uses its own child stream; its payload names the parent.
- `seq` is the positive, increasing per-thread sequence. Projection identity
  is `(thread_id, seq)` within the routed session. Do not confuse it with a
  transcript row's sequence or `cursor.seq`.
- `cursor` is the durable session-ledger position `{stream, seq}`. Current
  server emissions stamp it; decoders permit it to be absent for old fixtures.
  Resume with this cursor, not the per-thread sequence.
- `client_message_id` is optional and belongs only on `user_message`. Use it
  to reconcile an optimistic user message with its server reflection.
- `session_id` and optional `topic` route the notification. Preserve the
  emitted session key, including any topic suffix; do not assume it is a bare
  key. Old cursor/routing-less fixtures may omit routing; only those require
  the connection's ambient session context.
- `payload` uses the tagged union below. Unknown additive fields are ignored.

### 14.2 Payload

The JSON examples in this section are exercised against Rust serialization
and the TypeScript bridge. All ten current payload tags are represented.
Optional fields are omitted unless otherwise stated; nullable optional fields
also accept JSON null on input.

#### `user_message`

The user-message root of a foreground turn. `files` defaults to an empty
array and is omitted when empty. Background child streams have no user root.

```json
{ "type": "user_message", "data": { "text": "Read this", "files": [{ "path": "/tmp/input.txt", "mime": "text/plain", "size_bytes": 12 }] } }
```

#### `assistant_delta`

Append `text` to the specified `assistant_segment_id`. A turn can contain
multiple assistant iterations, each with a distinct segment id.

```json
{ "type": "assistant_delta", "data": { "text": "Working", "assistant_segment_id": "turn-1:assistant:1" } }
```

#### `reasoning_delta`

A reasoning fragment for the carrying turn, separate from visible answer text.

```json
{ "type": "reasoning_delta", "data": { "text": "Checking the input" } }
```

#### `assistant_persisted`

The canonical persisted text replaces streamed text for the SAME segment,
not every assistant segment in the thread. `meta.message_id` also matches
that row's hydrated identity, enabling transcript/replay deduplication.

```json
{ "type": "assistant_persisted", "data": { "text": "Done", "assistant_segment_id": "turn-1:assistant:1", "meta": { "message_id": "message-1", "persisted_at": "2026-10-07T00:00:00Z", "media": ["report.md"] } } }
```

#### `tool_start`

Open the tool card identified by `tool_call_id`. Optional
`arguments_preview` is bounded to 700 characters and is not replayable input.
UPCR-2026-061 adds optional `write_path` for `write_file`/`edit_file`: the
original string `path`, bounded to 1024 bytes and secret-redacted, so hydrate
can restore write artifacts when long content precedes the path in the preview.
File content is never replayed in this field. Clients advertise support with
`projection.write_path.v1`; old clients may ignore the additive field.

```json
{ "type": "tool_start", "data": { "tool_call_id": "tc-1", "name": "read_file", "arguments_preview": "path: input.txt" } }
```

#### `tool_progress`

Append progress for the identified tool call in sequence order.

```json
{ "type": "tool_progress", "data": { "tool_call_id": "tc-1", "message": "Reading" } }
```

#### `tool_end`

`status` is `complete`, `error`, `skipped`, or `aborted`. Optional `error`
and `reason` describe failures or non-execution; `output_preview` and `error`
are bounded to 2048 characters. Optional `duration_ms` is elapsed time.

```json
{ "type": "tool_end", "data": { "tool_call_id": "tc-1", "status": "complete", "output_preview": "Read 12 bytes", "duration_ms": 10 } }
```

#### `file_attached`

Carries the file plus a required `attachment_owner` object with optional
`assistant_segment_id` and `tool_call_id`. Use the explicit owner rather than
attaching to whichever bubble arrived most recently. An empty owner object is
valid when neither identity could be recovered.

```json
{ "type": "file_attached", "data": { "path": "/tmp/report.md", "mime": "text/markdown", "size_bytes": 42, "attachment_owner": { "assistant_segment_id": "turn-1:assistant:1", "tool_call_id": "tc-1" } } }
```

#### `turn_terminal`

The foreground terminal payload. Required `outcome` is `completed`,
`errored`, `interrupted`, or `rate_limited`; it replaces v1 `turn_completed`.
Optional `error` is `{code, message, data?}`. Optional `token_usage` contains
exact turn usage, not cumulative session usage. An absent total is unknown.
For output truncation, `error.data.partial_result.session_result` preserves
an actual fragment's identity; explicit null means no final fragment, while
an absent `partial_result` means legacy/unknown identity (UPCR-2026-030).

```json
{ "type": "turn_terminal", "data": { "outcome": "errored", "error": { "code": "output_truncated", "message": "Output limit reached", "data": { "partial_result": { "session_result": null } } }, "token_usage": { "input_tokens": 100, "output_tokens": 250 } } }
```

#### `background/spawn_complete`

A late task result closes its own child stream, leaving the foreground's
terminal intact. The envelope's `turn_id` is the child identity;
`parent_turn_id` links the result to the initiating foreground turn.
`response_to_client_message_id`, `tool_call_id`, and `media` are optional;
empty `media` is omitted. `message_id` is the durable transcript identity.

```json
{ "type": "background/spawn_complete", "data": { "parent_turn_id": "turn-1", "response_to_client_message_id": "prompt-1", "task_id": "task-1", "content": "Research finished", "tool_call_id": "tc-2", "message_id": "message-2", "source": "background", "persisted_at": "2026-10-07T00:00:01Z", "media": ["research.md"] } }
```

### 14.3 `MessageMeta`

Required `message_id` is an opaque stable row identifier, not necessarily a
UUID. Required `persisted_at` is RFC 3339. Optional `media` defaults to an
empty string array and is omitted when empty. The row identifier coalesces
hydrated messages with canonical projection records; it does not replace
per-thread envelope sequence identity.

### 14.4 `EnvelopeTokenUsage`

All five unsigned integer counters default to zero and are omitted when zero:
`input_tokens`, `output_tokens`, `reasoning_tokens`, `cache_read_tokens`, and
`cache_write_tokens`. A missing terminal `token_usage` object means the total
is unknown; it is distinct from an explicitly empty object (known zero).

### 14.5 `FileRef`

A user-message file has required `path` (string), `mime` (string), and
`size_bytes` (unsigned integer). A v2 `file_attached` payload adds its required
`attachment_owner` object to these fields.

### 14.6 Hard barrier semantics

A `turn_terminal` closes the carrying foreground thread, for EVERY outcome.
A `background/spawn_complete` closes its own child thread. Further envelopes
on a closed thread are duplicates or invalid post-terminal output, and must
not create more assistant/tool content. A new foreground turn uses a new
thread id. A late task result belongs to its separate child thread, never
reopens the parent's thread, and does not require another `turn_terminal`.

Within an open thread, a missing or non-monotonic sequence is a recovery
signal. Recover via `session/hydrate` / ledger cursor; a cursor sequence and a
per-thread sequence are not interchangeable. Retained hydrate replay may be
compacted; use its `projection_thread_sequences` checkpoints as documented
below instead of treating a compacted prefix as a fresh complete stream.

### 14.7 Capability negotiation and hydration

`projection.envelope.v1` is retired. Live and `session/open` replay delivery
of canonical v2 does not require a projection feature token. Negotiating
`projection.envelope.v2` still requests the richer `session/hydrate`
projection fields when its `messages` section is included:

- `replayed_envelopes`: retained background-child envelopes.
- `replayed_tool_envelopes`: retained tool-card projection envelopes.
- `replayed_projection_envelopes`: bounded canonical replay through the
  result cursor. Complete retained threads keep their sequence; compacted
  threads retain terminals and reconstruct visible content from messages and
  tool replay.
- `projection_thread_sequences`: highest included sequence per thread in the
  atomic ledger snapshot, used to resume live delivery after reconstruction.
- hydrated message `message_id` / `source`: identity and background provenance
  derived from retained projection evidence where available.

These replay arrays contain bare `EnvelopeV2` objects (the result's
`session_id` supplies routing), not JSON-RPC notifications. The same record
may occur in multiple arrays; coalesce by `(thread_id, seq)` rather than
appending duplicate cards. Omitting `messages` or the v2 token omits these
optional replay fields. Hydrate is bounded by retention and frame limits,
not an unlimited copy of the event ledger. Capability schema version stays 2.

## 15. Wave4-A — Adaptive Router + Queue Surface

The router/queue notifications and commands ship without a feature
flag — they are additive on the existing capabilities envelope. Clients
that don't recognize the methods drop them at the JSON-RPC parser. The
schema version remains `2`.

### 15.1 `router/status` (notification)

Adaptive routing snapshot pushed adjacent to `turn/started` and
`turn/completed`. No-op on connections whose session profile has no
`AdaptiveRouter` attached (single-provider config or
`adaptive_routing.enabled = false`).

```json
{
  "jsonrpc": "2.0",
  "method": "router/status",
  "params": {
    "kind": "router_status",
    "session_id": "local:demo",
    "provider_name": "zai/glm-5-turbo",
    "mode": "lane",
    "qos_ranking": true,
    "lane_scores": { "ollama/llama3.2": 0.62, "zai/glm-5-turbo": 0.21 },
    "circuit_breakers": { "ollama/llama3.2": "closed", "zai/glm-5-turbo": "closed" }
  }
}
```

`lane_scores` keys are deterministic (`BTreeMap` lex-sorted) so a client
that diffs successive snapshots gets stable key order. `mode` is the
lowercase string rendering of `AdaptiveMode` (`off` | `hedge` | `lane`).
`circuit_breakers` values are `"closed"` / `"open"` / `"half_open"` (the
last is reserved for a future tri-state breaker).

### 15.2 `router/failover` (notification)

Adaptive router crossed lanes. Emitted as durable so a reconnecting
client can catch up.

```json
{
  "jsonrpc": "2.0",
  "method": "router/failover",
  "params": {
    "kind": "router_failover",
    "session_id": "local:demo",
    "from_provider": "zai/glm-5-turbo",
    "to_provider": "ollama/llama3.2",
    "reason": "chat_error: 429 rate limited",
    "elapsed_ms": 12345,
    "turn_id": "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f"
  }
}
```

`reason` is free-text from `AdaptiveRouter`. `elapsed_ms` is the wall
time from initial provider attempt to failover decision. Optional
`turn_id` is the turn whose model call switched lanes (absent outside a
turn). `session/hydrate` returns the retained events, oldest first, as
optional `router_failovers` alongside `messages`, so a reload can attach
each switch to its turn.

### 15.3 `queue/state` (notification — client-emitted today)

Pending-queue snapshot. The queue is client-side (`octos-web`
`runtime/ui-protocol-send.ts`); the server never emits this variant.
The wire shape is defined here so a future server-side queue (or a TUI
client) can publish into the same DOM event channel:

```json
{
  "jsonrpc": "2.0",
  "method": "queue/state",
  "params": {
    "kind": "queue_state",
    "session_id": "local:demo",
    "pending_count": 3,
    "head_client_message_id": "cmid-12345"
  }
}
```

`head_client_message_id` is omitted when the queue is empty (the
in-flight turn has landed).

### 15.4 `router/set_mode` (RPC request)

Runtime mode toggle. Mode change is session-scoped — it persists for
the lifetime of the `AdaptiveRouter` (process lifetime today), not
across restarts.

```json
{
  "jsonrpc": "2.0",
  "id": "req-set-mode",
  "method": "router/set_mode",
  "params": {
    "session_id": "local:demo",
    "mode": "hedge"
  }
}
```

Response (success):

```json
{ "jsonrpc": "2.0", "id": "req-set-mode", "result": { "mode": "hedge" } }
```

Errors:

- `INVALID_PARAMS` with no `data` — unknown mode string. The valid set
  is `off` / `hedge` / `lane`.
- `INVALID_PARAMS` with `data: { "kind": "runtime_unavailable" }` —
  this session's profile has no `AdaptiveRouter` attached.

### 15.5 `router/get_metrics` (RPC request)

On-demand snapshot mirroring `router/status` (same payload shape minus
the `session_id` echo). Lets a client poll without subscribing to the
push channel.

```json
{
  "jsonrpc": "2.0",
  "id": "req-get-metrics",
  "method": "router/get_metrics",
  "params": { "session_id": "local:demo" }
}
```

Response:

```json
{
  "jsonrpc": "2.0",
  "id": "req-get-metrics",
  "result": {
    "provider_name": "zai/glm-5-turbo",
    "mode": "lane",
    "qos_ranking": true,
    "lane_scores": { "zai/glm-5-turbo": 0.21 },
    "circuit_breakers": { "zai/glm-5-turbo": "closed" }
  }
}
```

Error shape identical to `router/set_mode` (`runtime_unavailable` data
tag when no router is attached).

### 15.6 Behavioral guarantees

- `router/status` emitted at `turn/started` and `turn/completed`. Never
  in the middle of a turn (use `router/get_metrics` to poll).
- `router/failover` published per-attempt — emitting BEFORE the retry,
  so a transition is observable even when the retry itself fails.
- The router's failover broadcast channel is **non-blocking**: slow
  subscribers observe `RecvError::Lagged` and skip; the router NEVER
  stalls on a stuck client.
- `adaptive_routing.enabled = false` (or absence of the block) means
  no `AdaptiveRouter` is built — `router/*` methods return
  `runtime_unavailable`. This was a config-correctness fix in Wave4-A
  (the previous behavior was silent default-ON).

## 16. M15 Agent, Goal, And Loop Autonomy Notifications

These notifications are capability-related to `coding.autonomy.v1` and
the optional `coding.agent_control.v1`, `coding.goal_runtime.v1`, and
`coding.loop_runtime.v1` groups. They are typed in
`crates/octos-ui-protocol/src/ui_protocol.rs` and preserve compatibility with
the raw M15 AppUI fixture payloads.

Agent notifications:

- `agent/updated`: params are `{ "session_id": SessionKey, "agent": Agent }`.
  The backend sends this for native review specialists, CLI/MCP specialists,
  and mirrored `TaskSupervisor` background work. Mirrored task agents use a
  stable `agent_id` derived from the child session when available and expose
  `backend_kind` as either `spawn_child_session` or `task_supervisor:<tool>`.
- `agent/output/delta`: params are `{ "session_id": SessionKey,
  "agent_id": string, "cursor": { "offset": number }, "text": string }`.
- `agent/artifact/updated`: params are `{ "session_id": SessionKey,
  "agent_id": string, "artifacts": AgentArtifact[] }`.

Whenever an `agent/updated` transition enters a terminal state
(`completed`, `failed`, or `interrupted`), the backend queues a master
continuation through the same scatter-join scheduler. Repeating the same
terminal state must not queue duplicate continuations.

Goal notifications:

- `session/goal/updated`: params are `{ "session_id": SessionKey,
  "profile_id"?: string, "goal": Goal, "transition_actor": string }`.
- `session/goal/cleared`: params are `{ "session_id": SessionKey,
  "profile_id"?: string, "cleared": boolean, "goal": null,
  "transition_actor": string }`.

Loop notifications:

- `loop/updated`: params are `{ "session_id": SessionKey,
  "profile_id"?: string, "loop_id"?: string, "loop": Loop,
  "ok"?: boolean, "status"?: string, "deleted"?: boolean }`.
- `loop/fired`: params are `{ "session_id": SessionKey,
  "profile_id"?: string, "loop_id": string, "loop"?: Loop,
  "fire"?: LoopFire, "ok"?: boolean, "status"?: string }`.

`Agent`, `Goal`, and `Loop` shapes match UPCR-2026-021. String status
fields are open registries; clients must preserve unknown values. The
`LoopFire` object mirrors the `loop/fire_now` result object (`queued`,
optional `duplicate`, `continuation_id`, `dedupe_key`, `reason`,
`priority`, and `message`).


## Automatic workspace peer teams (`peer.workspace_team.v1`)

These methods extend the existing peer execution and durable continuation
machinery. Team identity is the authenticated profile plus the canonical
server workspace established by `session/open`. Clients cannot supply a team
storage path or sender identity. Hosted/staged peer sessions retain their
existing lifecycle and are not automatically admitted to workspace teams.

All three requests require `session_id`; `profile_id` is optional and follows
the existing connection/session profile validation. A successful session open
joins idempotently. A new coding launch chooses a fresh session ID; attaching
or resuming the same ID creates no additional member.

| Method | Additional request fields | Result |
| --- | --- | --- |
| `peer/team/list` | none | Team snapshot; subscribes this connection to updates |
| `peer/team/leader/set` | `agent_id`, `expected_revision` (integer) | Updated snapshot; stale revisions fail with invalid request |
| `peer/team/message` | `agent_id` **or** `broadcast:true`, `message`, `occurrence_id` | `{session_id, receipts:[{agent_id,status,error?}]}` |

Snapshot: `{session_id, workspace, revision, leader, members}`. Each member:
`{agent_id, session_id, role, attached, status, result_turn_id}`. `role` is
`coordinator` or `member`; `status` is `running` or `idle`; `attached` indicates
UI presence, not whether background execution is available. Result turn IDs
are nullable. Clients tolerate additional fields. `peer/team/updated` carries
the same full snapshot, coalesced on the two-second housekeeping tick.
Membership/leadership are persisted; presence is process-local. Revision changes
on membership or leader change. Disconnecting never replaces the coordinator.

Messages are 1–65536 bytes, nonblank. Occurrence IDs are 1–256 bytes. A caller
must reuse the occurrence ID when retrying an uncertain delivery. Each target
gets `queued`, `already_queued`, or `failed` (with an error); a queue receipt is
not a completed task. Broadcast excludes the caller. Targets must be in the
same team and have opened their workspace in this server incarnation. New
messages to a member currently opened in another workspace are rejected.
Queued messages remain scoped to the original workspace and wait for it to
reopen after restart. No automatic resend of user turns occurs.

Model tools use `peer_list`, `peer_send_input`, and `peer_gather`; coordinator
turns additionally receive `peer_assign`, which checks the persisted leadership
epoch at admission. Assignments already admitted can finish after a transfer.
Messages are attributed synthetic input, never direct human authorization.
The existing scheduler serializes delivery against active turns and approvals.

### Message record (`peer.team_message_record.v1`, UPCR-2026-RF506E103)

Each delivered message is committed to the recipient's history before the
model runs, as one `user` row with `source: "workspace_peer_message"` and
`participant` set to the sending agent id. Its `content` is the attributed
prompt the model is given, so a later turn never replays another agent's words
as a direct human instruction. The row is written for every recipient and is
never projected as a `user_message` envelope.

A connection that requests `peer.team_message_record.v1` additionally gets:

- `peer/team/message_received`, a durable notification routed on the recipient
  session: `{session_id, topic?, thread_id, message_id, seq, persisted_at,
  peer_message}`. It is emitted once when the row commits, before the reply it
  causes, and is replayed on reconnect.
- `peer_message` on the recorded row in `session/hydrate` and
  `session/rollback` results.

`peer_message` is `{from_agent, text, assignment?}`; `assignment` is omitted
when false. `seq`, `thread_id` and `message_id` are equal on the notification
and the hydrated row, so a client shows one record for both. Clients render
`peer_message`, attributed to `from_agent`, and never present the row as input
its own user typed.

The capability is never implied. A connection without it receives no
notification and no recorded row from `session/hydrate` or `session/rollback`;
`seq` stays the history index, so the omission does not renumber other rows.

For every connection the recorded row is not the person's prompt: it roots no
user turn counted by `session/rollback` `num_turns`, never titles the session,
and is never the `last_prompt` of `session/list`.

`server/instance.get` requires normal authenticated OUP access and is available
only on `serve --shared --solo --host 127.0.0.1`. It returns
`{version:1, instance_id, data_dir, cwd, protocol:"peer.workspace_team.v1"}`.
The corresponding owner-private `shared-instance.json` adds `pid`, `endpoint`
and `auth_token`. Clients validate the local endpoint and runtime path before
sending the token, then compare the authenticated returned identity. The
process-lifetime local credential is separate from dashboard admin rotation.

### Team workspaces (`team.workspaces.v1`, `team.conditional-writes.v1`, UPCR-2026-N175)

Advertised on authenticated, non-stdio, non-external WebSocket connections only
when `OCTOS_TEAM_WORKSPACES=1` is enabled and neither `--solo` nor
`--host-managed` is active; solo and unenabled deployments never advertise
these features or methods and refuse direct calls with `data.kind = "team_disabled"`.

- **Management & conditional writes**: `team/roster/get` (owner-only) returns
  `{tenant_id, owner_member_id, members, pending_invitations}` where each
  member carries `revision`, each grant carries `revision`, and each invitation
  carries `issuer_member_id` and `state` (`"pending" | "expired" | "revoked"`).
  `team/member/seat/set` takes `{membership_id, workspace_id, seat,
  member_revision?, grant_revision?}` (`member_revision` and `grant_revision`
  must be sent together or both omitted; partial pair returns `-32602`) and
  returns `{membership_id, workspace_id, seat, member_revision, grant_revision}`.
  `team/member/remove` takes `{membership_id, member_revision?}` and returns
  `{membership_id, removed: true, member_revision}`. Inside the same SQLite
  `IMMEDIATE` transaction, Core re-checks active owner authority, loads the
  target member row (including `removed` rows), and validates the expected
  revisions: any revision mismatch or already-removed target on a conditional
  write fails with `-32600` (`data.kind = "team_revision_conflict"`) with no
  mutation and no `team/grant/revoked` notification. Truly nonexistent
  `membership_id` or unconditional removal of a removed member returns
  `data.kind = "not_found"`.
- **Invitations & invariants**: `team/invitation/create` takes
  `{email, workspace_id, seat, expires_in_secs?}` and atomically revokes any
  prior `open` row for `(tenant_id, recipient_email, workspace_id)` before
  inserting the new row. `team/invitation/resend` takes `{invitation_id,
  expires_in_secs?}` and returns `{invitation_id, token, workspace_id,
  workspace_label, email, seat, expires_at}`. Plaintext tokens appear only in
  `create`/`resend` success receipts and are stored as SHA-256 digests.
  **Single-open invariant**: at most one `open` invitation exists per
  `(tenant_id, recipient_email, workspace_id)` (enforced in the `IMMEDIATE`
  transaction and by a DB partial unique index); `resend` rejects `accepted` or
  superseded rows with `data.kind = "team_revision_conflict"` so an older
  higher-privilege invitation can never resurrect. **Current-issuer
  invariant**: `resend` rebinds `issuer_member_id` to the current active owner
  so resent invitations remain valid for `team/invitation/preview` and
  `team/invitation/accept` after owner replacement.
- **Scoped workspace access & revocation**: `team/workspace/{files/list,
  files/search,file/read,file/write,preview/sign}` enforce active membership,
  seat (`editor` vs read-only `reviewer` -> `team_seat_read_only`), and live
  revisions. Downgrades, removals, and account deletions emit
  `team/grant/revoked` (`{membership_id, workspace_id?, new_seat?,
  member_revision, grant_revision, reason}`). See `UPCR-2026-N175` for the full
  method table and error kinds.

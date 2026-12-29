# Octos UI Protocol Wire Inventory

Status: Octos 3.0 ships **`octos-ui/v2`** (`schema_version = 2`) for
the slim wire surface; the table below preserves the historical Octos 2.x
`octos-ui/v1alpha1` wire inventory for reference and migration.
(Historical `scripts/lint-ui-protocol-inventory.py` was retired in #3514.)
Protocol (Octos 3.0): `octos-ui/v2` (`schema_version = 2`, `UI_PROTOCOL_V2`)
Protocol (Octos 2.x legacy): `octos-ui/v1alpha1` (`schema_version = 1`, deprecated `UI_PROTOCOL_V1`)

Authoritative sources for Octos 3.0 (`octos-ui/v2`):

- protocol constants, methods, features, and events:
  [crates/octos-ui-protocol/src/lib.rs](../crates/octos-ui-protocol/src/lib.rs)
  (`UI_PROTOCOL_V2`, `UI_PROTOCOL_V2_SCHEMA_VERSION`, `methods::ALL_BASE_METHODS`,
  `methods::TEAM_METHODS`, `events::ALL_BASE_EVENTS`, `events::TEAM_EVENTS`,
  `features::BASE_FEATURES`)
- payload types: [crates/octos-ui-protocol/src/types.rs](../crates/octos-ui-protocol/src/types.rs)
  (`UiProtocolVersion`, `CapabilitiesPayload`, `ServerInstanceResult`)
- JSON-RPC dispatcher and capability advertisement:
  [crates/octos-server/src/rpc.rs](../crates/octos-server/src/rpc.rs),
  WebSocket transport in [crates/octos-server/src/ws.rs](../crates/octos-server/src/ws.rs),
  and stdio transport in [crates/octos-server/src/stdio.rs](../crates/octos-server/src/stdio.rs)

Historical Octos 2.x (`octos-ui/v1alpha1`) inventory (retained below for migration reference):

- commands: `crates/octos-ui-protocol/src/ui_protocol.rs::UI_PROTOCOL_FIRST_SERVER_METHODS`,
  `crates/octos-server/src/api/oup/constants.rs::APPUI_EXTRA_METHODS`, and the
  assembled server method table in
  `crates/octos-server/src/api/oup/rpc_autonomy.rs::ui_protocol_server_supported_methods`
  (including `notification_rpc::METHODS` and
  `crates/octos-ui-protocol/src/im_group_bindings.rs::METHODS`)
- notifications:
  `crates/octos-ui-protocol/src/ui_protocol.rs::UI_PROTOCOL_NOTIFICATION_METHODS`
- executable route enforcement: `ui_protocol_server_supported_methods()` in
  `crates/octos-server/src/api/oup/rpc_autonomy.rs` and the WS/stdio dispatcher
  in `crates/octos-server/src/api/ui_protocol_transport.rs` /
  `crates/octos-server/src/api/oup/driver.rs`
- historical (deleted by #3514, no longer executable): the Core-side
  `e2e/` conformance fixture and parity runner; fixture replay lives on the
  octoscode-web side (T-0929 decision)

## Commands

| Method | Status |
|---|---|
| `client_hello` | shipped AppUI extra, stdio/websocket negotiation |
| `config/capabilities/list` | shipped AppUI extra, UPCR-2026-017 |
| `profile/local/create` | shipped, UPCR-2026-018 |
| `server/shutdown` | shipped local-solo AppUI extra, UPCR-2026-032; stops this `octos serve` exactly as Ctrl+C would |
| `server/instance.get` | raw AppUI extra; public identity of the authenticated shared local runtime |
| `peer/team/list` | raw AppUI extra; profile/workspace-scoped membership and update subscription |
| `peer/team/leader/set` | raw AppUI extra; user coordinator transfer with expected revision |
| `peer/team/message` | raw AppUI extra; durable attributed direct/broadcast message receipts |
| `session/open` | shipped base method; optional `client_commands` param UPCR-2026-037; `accepted_client_commands` result field UPCR-2026-038; optional opaque `session_ref` resume path UPCR-2026-060; optional `work_mode` param and result field UPCR-2026-R6982BEFC; a chat opens only in its own folder, UPCR-2026-R1EFC56A3 |
| `session/create` | capability-gated create in a registered Workspace, UPCR-2026-060 |
| `session/chat/create` | capability-gated create of a chat with its own server-made folder, UPCR-2026-R1EFC56A3 |
| `im/status/get` | capability-gated authenticated redacted read-only IM status snapshot, UPCR-2026-R0181A057 |
| `workspace/list` | capability-gated durable Workspace catalog, UPCR-2026-060 |
| `workspace/register` | capability-gated Workspace registration with approved-root checks, UPCR-2026-060 |
| `workspace/get` | capability-gated Workspace summary lookup, UPCR-2026-060 |
| `catalog/bootstrap` | capability-gated authenticated bounded Workspace/SessionRef page, UPCR-2026-R9631FCFB |
| `session/list` | shipped REST-to-WS method; negotiated SessionRef catalog UPCR-2026-060; negotiated per-profile chat listing `{work_mode: "chat"}` UPCR-2026-R1EFC56A3 |
| `session/history/search` | raw AppUI method; visible text in one authorized catalog |
| `session/history/list` | raw AppUI method; authorized profiles and known project stores |
| `session/snapshot` | shipped REST-to-WS method |
| `session/messages_page` | shipped REST-to-WS method |
| `session/status.get` | shipped REST-to-WS method |
| `session/files.list` | shipped REST-to-WS method |
| `session/delivered_text/open` | negotiated local AppUI extension to read an editable original, UPCR-2026-R36BA863C |
| `session/delivered_text/save` | negotiated local AppUI extension to commit one versioned user edit, UPCR-2026-R36BA863C |
| `session/turn_commit/prepare` | Review complete writer-proven mutations in a Code turn, UPCR-2026-RF89F478A |
| `session/turn_commit/apply` | Publish the confirmed local Git commit or replay its receipt, UPCR-2026-RF89F478A |
| `session/files/read` | capability-gated read-only session workspace file chunks, UPCR-2026-057 |
| `session/execution_environment/read` | capability-gated read-only actual backend/image/tool probe, UPCR-2026-067 |
| `session/tasks.list` | shipped REST-to-WS method |
| `session/workspace.get` | shipped REST-to-WS method |
| `session/title.set` | shipped REST-to-WS method |
| `session/delete` | shipped REST-to-WS method |
| `session/status/read` | shipped AppUI extra, UPCR-2026-017; authenticated existing-session scope UPCR-2026-RC81B9296; durable recovery/fail-closed storage UPCR-2026-R2E4C10A7; host-external advertisement filter UPCR-2026-R63A91C4E |
| `session/hydrate` | shipped, UPCR-2026-009; bounded message bodies and optional `message_cursor` reads, UPCR-2026-R69DCBC9B; explicit full-history export selection UPCR-2026-R2B71E5ED |
| `thread/graph/get` | shipped, UPCR-2026-010 |
| `turn/state/get` | shipped, UPCR-2026-011; `running` field UPCR-2026-031 |
| `turn/start` | shipped base method; optional `origin` on a host-owned app peer's session or sharing request context (UPCR-2026-034, shared peer conversation; parallel person context) |
| `turn/interrupt` | shipped base method, UPCR-2026-008 typed fields |
| `approval/respond` | shipped base method, UPCR-2026-001 optional fields |
| `approval/scopes/list` | shipped, UPCR-2026-001 |
| `approval/scopes/revoke` | shipped, UPCR-2026-R3F8ED0A0 |
| `permission/profile/list` | shipped, UPCR-2026-018; authenticated existing-session scope UPCR-2026-RC81B9296; durable recovery/fail-closed storage UPCR-2026-R2E4C10A7; host-external advertisement filter UPCR-2026-R63A91C4E |
| `permission/profile/set` | shipped, UPCR-2026-018; authenticated existing-session scope UPCR-2026-RC81B9296; durable recovery/fail-closed storage UPCR-2026-R2E4C10A7; host-external advertisement filter UPCR-2026-R63A91C4E |
| `diff/preview/get` | shipped base method |
| `task/output/read` | shipped, UPCR-2026-006 |
| `task/list` | shipped, UPCR-2026-005 |
| `task/cancel` | shipped, UPCR-2026-005 |
| `task/restart_from_node` | shipped, UPCR-2026-005 |
| `task/artifact/list` | shipped, UPCR-2026-019 |
| `task/artifact/read` | shipped, UPCR-2026-019 |
| `agent/list` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/status/read` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/output/read` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/artifact/list` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/artifact/read` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/interrupt` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/close` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `session/goal/get` | shipped, UPCR-2026-021 |
| `session/goal/set` | shipped, UPCR-2026-021 |
| `session/goal/clear` | shipped, UPCR-2026-021 |
| `session/goal/operator_transition` | shipped, UPCR-2026-021 |
| `loop/create` | shipped, UPCR-2026-021 |
| `loop/list` | shipped, UPCR-2026-021 |
| `loop/delete` | shipped, UPCR-2026-021 |
| `loop/pause` | shipped, UPCR-2026-021 |
| `loop/resume` | shipped, UPCR-2026-021 |
| `loop/fire_now` | shipped, UPCR-2026-021 |
| `review/start` | shipped, UPCR-2026-019 |
| `system/status.get` | shipped REST-to-WS method |
| `content/list` | shipped REST-to-WS method; auth-bound unavailable over unauthenticated stdio |
| `content/delete` | shipped REST-to-WS method; auth-bound unavailable over unauthenticated stdio |
| `content/bulk_delete` | shipped REST-to-WS method; auth-bound unavailable over unauthenticated stdio |
| `router/set_mode` | shipped adaptive-router method |
| `router/get_metrics` | shipped adaptive-router method |
| `auth/status` | shipped AppUI extra, UPCR-2026-017 |
| `auth/send_code` | shipped AppUI extra, UPCR-2026-017 |
| `auth/verify` | shipped AppUI extra, UPCR-2026-017 |
| `auth/me` | shipped AppUI extra; auth-bound unavailable over unauthenticated stdio |
| `auth/logout` | shipped AppUI extra; auth-bound unavailable over unauthenticated stdio |
| `profile/llm/catalog` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/list` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/upsert` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/select` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/delete` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/test` | shipped AppUI extra, UPCR-2026-017 |
| `profile/llm/fetch_models` | shipped AppUI extra, UPCR-2026-017 |
| `mcp/status/list` | shipped AppUI extra, UPCR-2026-017; live enabled/closed state, UPCR-2026-062 |
| `mcp/connector/create` | profile-scoped create, gate `mcp.connector.manage.v1`, UPCR-2026-062 |
| `mcp/connector/update` | profile-scoped update, gate `mcp.connector.manage.v1`, UPCR-2026-062 |
| `mcp/connector/delete` | idempotent profile-scoped delete, gate `mcp.connector.manage.v1`, UPCR-2026-062 |
| `mcp/connector/set_enabled` | persistent enable/disable, gate `mcp.connector.manage.v1`, UPCR-2026-062 |
| `mcp/connector/reconnect` | rate-limited runtime reconnect, gate `mcp.connector.manage.v1`, UPCR-2026-062 |
| `mcp/oauth/start` | one-time OAuth flow with allowed-origin or manual callback, gate `mcp.oauth.v1`, UPCR-2026-062 |
| `mcp/oauth/complete` | state/iss-validated callback exchange and scoped token storage, gate `mcp.oauth.v1`, UPCR-2026-062 |
| `mcp/oauth/cancel` | idempotent OAuth flow cancellation, gate `mcp.oauth.v1`, UPCR-2026-062 |
| `mcp/oauth/revoke` | profile-scoped token deletion and reconnect, gate `mcp.oauth.v1`, UPCR-2026-062 |
| `tool/status/list` | shipped AppUI extra, UPCR-2026-017 / UPCR-2026-020 |
| `profile/skills/list` | shipped AppUI extra when profile store is configured; optional package-local `skills[].description` (UPCR-2026-R54FDFF12) |
| `profile/skills/registry/search` | shipped AppUI extra when profile store is configured; result adds `server_platform` (Core host platform, UPCR-2026-R79767D0C) |
| `profile/skills/install` | shipped AppUI extra when profile store is configured |
| `profile/skills/install_reviewed` | shipped AppUI extra when profile store is configured, gate `profile.skills.reviewed_install.v1`, UPCR-2026-R48CB467B |
| `profile/skills/remove` | shipped AppUI extra when profile store is configured |
| `skill/action/list` | shipped AppUI extra, UPCR-2026-044 |
| `skill/action/invoke` | shipped AppUI extra, UPCR-2026-044 |
| `skill/action/job/list` | shipped AppUI extra, UPCR-2026-045 |
| `skill/action/job/read` | shipped AppUI extra, UPCR-2026-045 |
| `skill/action/job/retry` | authenticated AppUI WebSocket, UPCR-2026-R53A7D202 |
| `skill/action/job/dismiss` | authenticated AppUI WebSocket, UPCR-2026-R9E28B0DC |
| `voice/admit` | shipped AppUI extra, gate `voice.asr_admission.v1`; ASR-only preflight for uploaded audio, never starts an LLM turn |
| `voice/commit_admission` | shipped AppUI extra, gate `voice.asr_admission.v1`; consumes a speech admission and starts the admitted turn |
| `onboarding/workspace_probe` | shipped local-solo AppUI extra |
| `onboarding/workspace_list` | shipped local-solo AppUI extra, gate `onboarding.workspace_browse.v1` (WEB-WORKSPACE-BROWSER-CONTRACT-5000) |
| `onboarding/workspace_create` | shipped local-solo AppUI extra, gate `onboarding.workspace_browse.v1` (WEB-WORKSPACE-BROWSER-CONTRACT-5000) |
| `session/btw` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `user_question/respond` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `session/rollback` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `session/append_message` | shipped, UPCR-2026-042 — record-only history write (no turn, no model call); optional `session_ref` binding selection and connection-scoped resolution UPCR-2026-060 |
| `session/fork` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/create` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/list` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/pause` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/resume` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/delete` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `memory/overview` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `memory/entity` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `memory/search` | shipped; Recall/Knowledge index search (docs/adr/personal-memory-tiers.md, 2026-09-16) |
| `memory/load` | shipped; Recall/Knowledge record load + bank page (docs/adr/personal-memory-tiers.md, 2026-09-16) |
| `memory/ingest` | shipped; app records into the Recall index (docs/adr/personal-memory-tiers.md, 2026-09-16) |
| `memory/request` | explicit authenticated remember/correct/forget admission; accepted is not completion; a resent id reports `failed` with a reason once consolidation parked it, UPCR-2026-RDC3DC04D |
| `memory/promote` | authenticated source-filtered Document nomination into existing consolidation |
| `memory/entries` | structured `{id, text, version}` list of the profile's MEMORY.md entries, honestly truncated, UPCR-2026-RD1002E7E |
| `memory/edit` | synchronous verbatim entry edit preconditioned on `version`; no model call, UPCR-2026-RD1002E7E |
| `memory/records` | profile-scoped keyset pages of Recall documents and episodes, with content versions, UPCR-2026-RB971189D |
| `memory/record_sources` | keyset pages of distinct sources for those records, UPCR-2026-RB971189D |
| `memory/record_delete` | durable version-conditional removal from the profile Recall index, UPCR-2026-RB971189D |
| `memory/delete` | synchronous entry delete with id-bound-forget scrub semantics, preconditioned on `version`, UPCR-2026-RD1002E7E |
| `cron/create` | capability-gated create with server id and exact session/profile origin, UPCR-2026-058 |
| `cron/delete` | idempotent delete with profile authorization, UPCR-2026-058 |
| `notification/get` | authenticated interactive read of an owned subscription, eligible private destinations and delivery receipts |
| `notification/set` | authenticated revision-checked set or revoke for a canonical session or cron job |
| `im/group_binding/list` | authenticated owner read of one workspace's paginated group bindings and destinations |
| `im/group_binding/pair` | create a proof challenge for a verified private destination |
| `im/group_binding/set` | activate a verified pairing or replace a roster at the expected collection revision |
| `im/group_binding/revoke` | revoke one binding at the expected collection revision |
| `notification/resolve` | authenticated, read-only resolution of a notification event with ownership and expiry checks |
| `cron/list` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `cron/toggle` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `launch/resolve` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `smart_home/status.get` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `smart_home/device.list` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `smart_home/device.command` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `smart_home/camera.stream_start` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `smart_home/camera.stream_stop` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `profile/sub_providers/list` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `profile/sub_providers/upsert` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `profile/sub_providers/remove` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `snapshot/list` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `snapshot/restore` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `peer/prepare` | shipped; optional ordinary-peer `inputs` advertised by `peer.prepare.inputs.v1` (UPCR-2026-R6D93A209) |
| `peer/gather` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `peer/model/set` | shipped; UPCR-2026-034 host-owned app peers |
| `peer/context/open` | shipped; UPCR-2026-034 host-owned app peers; optional `share_history` (parallel person context with shared history, amended 2026-09-29) |
| `peer/context/close` | shipped; UPCR-2026-034 host-owned app peers |
| `peer/tools/register` | shipped; UPCR-2026-035 host-registered peer tools |
| `peer/tool/result` | shipped; UPCR-2026-035 host-registered peer tools |
| `peer/input/reject` | shipped; UPCR-2026-035 host-registered peer tools (#2618) |
| `session/tool_list/set` | shipped; UPCR-2026-035 durable host session tool list (#2605) |
| `session/tool_list/get` | shipped; UPCR-2026-035 durable host session tool list (#2605) |
| `peer/purge` | shipped; UPCR-2026-034 host-owned app peers (#2604): erase a peer and free its binding |
| `peer/tools/unregister` | shipped; UPCR-2026-035 host-registered peer tools (host releases a peer) |
| `peer/host/rotate` | shipped; UPCR-2026-071 owner rotates a host-owned app peer's host token (old token required, new token returned once) |
| `turn/steer` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `session/compact` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `session/compact/mode/set` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `team/owner/set` | opt-in team workspaces (`team.workspaces.v1`), deployment admin designates team owner, UPCR-2026-N175 |
| `team/workspace/create` | opt-in team workspaces (`team.workspaces.v1`), owner creates managed workspace root, UPCR-2026-N175 |
| `team/workspace/list` | opt-in team workspaces (`team.workspaces.v1`), authenticated caller's effective workspace grants, UPCR-2026-N175 |
| `team/invitation/create` | opt-in team workspaces (`team.workspaces.v1`), owner issues single-use invite (revokes prior open row), UPCR-2026-N175 |
| `team/invitation/preview` | opt-in team workspaces (`team.workspaces.v1`), named-account state preview (`open`/`accepted`/`expired`/`revoked`/`wrong_account`), UPCR-2026-N175 |
| `team/invitation/accept` | opt-in team workspaces (`team.workspaces.v1`), atomic single-use invite consumption, UPCR-2026-N175 |
| `team/invitation/revoke` | opt-in team workspaces (`team.workspaces.v1`), owner revokes open invite, UPCR-2026-N175 |
| `team/invitation/resend` | opt-in conditional team writes (`team.conditional-writes.v1`), rotates token/TTL and rebinds current owner issuer on latest non-accepted row, UPCR-2026-N175 |
| `team/roster/get` | opt-in team workspaces (`team.workspaces.v1`, `team.conditional-writes.v1`), owner roster with revisions and invitation states, UPCR-2026-N175 |
| `team/member/seat/set` | opt-in conditional team writes (`team.conditional-writes.v1`), paired `member_revision`/`grant_revision` check (`team_revision_conflict`), UPCR-2026-N175 |
| `team/member/remove` | opt-in conditional team writes (`team.conditional-writes.v1`), conditional `member_revision` check (`team_revision_conflict`), UPCR-2026-N175 |
| `team/member/login_link` | owner mints a one-time login link (24 h) for a non-admin member: `{membership_id}` → `{membership_id, token, expires_at}`; the web signs in with `POST /api/auth/link` |
| `team/workspace/files/list` | opt-in team workspaces (`team.workspaces.v1`), scoped workspace directory listing, UPCR-2026-N175 |
| `team/workspace/files/search` | opt-in team workspaces (`team.workspaces.v1`), scoped search (empty for non-members), UPCR-2026-N175 |
| `team/workspace/file/read` | opt-in team workspaces (`team.workspaces.v1`), scoped file read, UPCR-2026-N175 |
| `team/workspace/file/write` | opt-in team workspaces (`team.workspaces.v1`), owner/editor write with commit-time revision re-check, UPCR-2026-N175 |
| `team/workspace/preview/sign` | opt-in team workspaces (`team.workspaces.v1`), short-lived signed preview/download URLs, UPCR-2026-N175 |

## Notifications

This table includes registered internal/legacy source names. Current server
WebSocket/stdio delivery projects assistant, tool, attachment, and terminal
source records into canonical `projection/envelope` v2; those raw names do not
form an additional live stream. See the [spec §14](OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md#14-canonical-v2-projection-envelope).

| Method | Status |
|---|---|
| `session/open` | shipped open/resume notification; carries `accepted_client_commands` (UPCR-2026-038) |
| `turn/started` | shipped base notification |
| `turn/completed` | internal/legacy source; delivered through canonical v2 projection |
| `turn/error` | internal/legacy source; delivered through canonical v2 projection |
| `turn/steer_dropped` | shipped steer return notification, UPCR-2026-033 |
| `context/state_reported` | shipped live token-estimate notification (context.state.v1) |
| `message/delta` | internal/legacy source; delivered through canonical v2 projection |
| `message/reasoning_delta` | internal/legacy source; delivered through canonical v2 projection |
| `tool/started` | internal/legacy source; delivered through canonical v2 projection |
| `tool/progress` | internal/legacy source; delivered through canonical v2 projection |
| `tool/completed` | internal/legacy source; delivered through canonical v2 projection |
| `approval/requested` | shipped base notification, UPCR-2026-001 |
| `approval/auto_resolved` | shipped durable approval notification |
| `approval/decided` | shipped durable approval notification |
| `approval/cancelled` | shipped durable approval notification |
| `user_question/requested` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `user_question/cancelled` | durable terminal question notification; gated by `user_question.v1` (UPCR-2026-055) |
| `task/updated` | shipped, UPCR-2026-004 |
| `plan/updated` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `task/output/delta` | shipped task output notification |
| `progress/updated` | shipped typed progress notification |
| `warning` | shipped base notification |
| `protocol/replay_lossy` | shipped backpressure/replay notification |
| `turn/spawn_complete` | internal/legacy source; delivered through canonical v2 projection |
| `file/attached` | internal/legacy source; delivered through canonical v2 projection |
| `visual/generating` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `visual/succeeded` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `visual/failed` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `voice/exit` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `skill/action/job/updated` | shipped AppUI extra notification, UPCR-2026-045 |
| `voice/audio_chunk` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `projection/envelope` | shipped canonical v2 live/replay on every connection; spec §14 |
| `session/event` | shipped, UPCR-2026-014 |
| `router/status` | shipped adaptive-router notification |
| `router/failover` | shipped adaptive-router notification |
| `queue/state` | known client-emitted queue notification |
| `agent/updated` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `peer/tool/call` | shipped raw notification to the registering host connection, UPCR-2026-035 |
| `peer/tool/cancel` | shipped raw notification to the registering host connection, UPCR-2026-035 |
| `peer/input` | shipped raw notification to the registering host connection, UPCR-2026-035 |
| `agent/output/delta` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `agent/artifact/updated` | shipped, UPCR-2026-019 / UPCR-2026-021 |
| `session/goal/updated` | shipped, UPCR-2026-021 |
| `session/goal/cleared` | shipped, UPCR-2026-021 |
| `loop/updated` | shipped, UPCR-2026-021 |
| `loop/fired` | shipped, UPCR-2026-021 |
| `monitor/fired` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/updated` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `monitor/expired` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `context/compaction_completed` | shipped M16 context lifecycle notification |
| `context/compaction_started` | shipped M16 context lifecycle notification |
| `context/normalization_reported` | shipped M16 context lifecycle notification |
| `session/orchestration` | shipped whole-job orchestration indicator, UPCR-2026-033 |
| `peer/staged` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `peer/closed` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `background/activity` | shipped; backfilled from code constants (spec-vs-impl audit 2026-08-21) |
| `peer/team/message_received` | durable record of a delivered workspace peer message; gated by `peer.team_message_record.v1` (UPCR-2026-RF506E103) |
| `team/grant/revoked` | opt-in team workspaces (`team.workspaces.v1`), live downgrade/removal/deletion revocation notice, UPCR-2026-N175 |

> **Audit note:** commands are reconciled against the live code method lists
> (`UI_PROTOCOL_FIRST_SERVER_METHODS` in `crates/octos-ui-protocol/src/ui_protocol.rs`,
> `APPUI_EXTRA_METHODS` in `crates/octos-server/src/api/oup/constants.rs`, and
> `ui_protocol_server_supported_methods` in `crates/octos-server/src/api/oup/rpc_autonomy.rs`).
> Notifications above are the full `UI_PROTOCOL_NOTIFICATION_METHODS` list.
> `message/persisted` (UPCR-2026-012) was **retired**: the ledger explicitly skips it
> (`ui_protocol_ledger.rs:1001`) and tests assert no new frame carries it; its
> successor is `projection/envelope`.

## Reconciliation Decisions

- UPCR-2026-001, UPCR-2026-002, and UPCR-2026-003 are restored as accepted
  documents because the spec linked them and code already ships their surfaces.
- `approval/scopes/list`, `approval/auto_resolved`, `approval/decided`,
  `approval/cancelled`, `progress/updated`, and `protocol/replay_lossy` are
  documented as shipped wire-visible methods/notifications rather than
  internal implementation details.
- `onboarding/workspace_probe` is added to the executable route inventory
  because `APPUI_EXTRA_METHODS` advertises it for local-solo deployments.
- `onboarding/workspace_list` and `onboarding/workspace_create` join it for
  the same reason: `APPUI_EXTRA_METHODS` advertises both for local-solo
  deployments, behind the `onboarding.workspace_browse.v1` feature advertised
  next to `onboarding.workspace_probe.v1`. Tenant/cloud deployments advertise
  neither the methods nor the feature, and refuse a direct call with
  `profile_local_unsupported`.
- `auth/logout` and all `content/*` methods are recorded as auth-bound
  unavailable over unauthenticated stdio, matching
  `APPUI_STDIO_AUTH_BOUND_UNAVAILABLE_METHODS`.

## Conditional raw notifications

`peer/team/updated` is emitted for clients subscribed by `peer/team/list` or
`peer/team/leader/set`, under `peer.workspace_team.v1`. It carries a full team
snapshot. This raw AppUI extension is handled before the typed notification
codec by compatible clients and is not part of `UI_PROTOCOL_NOTIFICATION_METHODS`.
See the workspace-team contract in the OUP specification and
`crates/octos-server/src/api/ui_protocol_workspace_team.rs`.

The seven `memory/*` methods also accept optional `session_id`, gated by
`memory.session_scope.v1` (UPCR-2026-068). Omission keeps auth-profile routing;
explicit scope uses the authorized session binding.


### Durable background runs

| Method | Capability | Transport |
| --- | --- | --- |
| `task/run/list` | `task.background_runs.v1` and `workspace.session_refs.v1` | Authenticated WebSocket |
| `task/run/read` | `task.background_runs.v1` and `workspace.session_refs.v1` | Authenticated WebSocket |
| `task/run/resume` | `task.background_runs.v1` and `workspace.session_refs.v1` | Authenticated WebSocket |

See [UPCR-2026-R94F8B0DC](https://github.com/octos-org/octos/blob/release/v2/docs/OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R94F8B0DC_DURABLE_BACKGROUND_RUNS.md) for revisions, replay, and retained deliveries.

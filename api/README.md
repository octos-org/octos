# Octos UI Protocol on next

Octos 3.0 uses `octos-ui/v2` with schema version 2. The [protocol crate](../crates/octos-ui-protocol/src/lib.rs) defines the method names, feature flags and 1 MiB text frame limit. See [wire types](../crates/octos-ui-protocol/src/types.rs), [peer types](../crates/octos-ui-protocol/src/peers.rs), [board types](../crates/octos-ui-protocol/src/board.rs), [OASP control types](../crates/octos-ui-protocol/src/oasp.rs), the [JSON-RPC codec](../crates/octos-ui-protocol/src/rpc.rs) and [server handlers](../crates/octos-server/src/rpc/mod.rs) for the current implementation.

## Client sequence

1. Connect to `/api/ui-protocol/ws` or use [stdio](../docs/CONFIGURATION.md#serving-clients). Request `config/capabilities/list` before relying on optional features.
2. Use `session/list` to find an existing session or `session/open` to open one. Use `session/hydrate` and `session/messages_page` to load state and history.
3. Submit `turn/start`. Handle approval requests with `approval/respond` and user questions with `user_question/respond`.
4. Inspect the current turn with `turn/state/get`. Use `turn/interrupt` to stop the intended turn.

## Octos 3.0 Collaboration, OASP Control & CodeMode Features

Advertised under `capabilities.supported_features`:

- **`peers.v1` / `peers.app_binding.v1`** — Persistent Task Peers and Host-Owned App Peers:
  - Methods: `peer/prepare`, `peer/list`, `peer/get`, `peer/send_input`, `peer/fork`, `peer/gather`, `peer/close`, `peer/reopen`, `peer/purge`, `peer/context/open`, `peer/context/close`, `peer/tools/register`, `peer/tool/result`.
  - Notifications: `peer/updated`, `peer/input`, `peer/tool/call`, `peer/tool/cancel`, `subagent/updated`.
  - Security invariants: host-owned app peers mint a 256-bit `host_token` verified in constant time (SHA-256), reject overlapping workspaces or `memory_namespace`s, verify canonical bound directories (`verify_bound_dir`), enforce connection-owned host-tool dispatch (`peer/tools/register` + `peer/tool/result`), keep request contexts (`#peerctx-<slug>.<context_id>`) as separate sessions with sibling isolation, and refuse `peer_respond` on host-owned peers.
- **`board.v1`** — Shared Agent Blackboard & CAS Task DAG:
  - Methods: `board/post`, `board/read`, `board/task/create`, `board/task/list`, `board/task/claim`, `board/task/update`.
  - Notifications: `board/post/created`, `board/task/updated`.
  - Enforces session read/write authorization, bounded reads (`<= 50`), max 256 tasks per board, optimistic `expected_revision` CAS, `blocked_by` DAG enforcement, advisory `write_scopes` overlap warnings, `@mention` peer wake, and tenant-verified OASP semantic anchor relay.
- **`oasp.control.v1`** — Native OASP v0.3.0 Engine & Semantic KV Control:
  - Methods: `oasp/status`, `oasp/anchors/list`, `oasp/anchor/prefetch`, `oasp/anchor/drop`.
  - Notifications: `budget/warning`.
- **`codemode.v1`** — Hermetic `boa_engine` JS programmatic tool calling (`run_code`) for batched read-only inspections.

The dated v1 specification and wire inventory preserve migration history. The feature requirements files describe proposed client and server behavior. Use the v2 types and advertised capabilities to determine availability in a running build.

OASP connects Octos to a model provider. See [GAAC inference](../docs/GAAC.md) for that connection.

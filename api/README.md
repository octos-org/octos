# Octos UI Protocol on next

Octos 3.0 uses `octos-ui/v2` with schema version 2. The [protocol crate](../crates/octos-ui-protocol/src/lib.rs) defines the method names, feature flags and 1 MiB text frame limit. See [wire types](../crates/octos-ui-protocol/src/types.rs), the [JSON-RPC codec](../crates/octos-ui-protocol/src/rpc.rs) and [server handlers](../crates/octos-server/src/rpc.rs) for the current implementation.

## Client sequence

1. Connect to `/api/ui-protocol/ws` or use [stdio](../docs/CONFIGURATION.md#serving-clients). Request `config/capabilities/list` before relying on optional features.
2. Use `session/list` to find an existing session or `session/open` to open one. Use `session/hydrate` and `session/messages_page` to load state and history.
3. Submit `turn/start`. Handle approval requests with `approval/respond` and user questions with `user_question/respond`.
4. Inspect the current turn with `turn/state/get`. Use `turn/interrupt` to stop the intended turn.

The dated v1 specification and wire inventory preserve migration history. The feature requirements files describe proposed client and server behavior. Use the v2 types and advertised capabilities to determine availability in a running build.

OASP connects Octos to a model provider. See [GAAC inference](../docs/GAAC.md) for that connection.

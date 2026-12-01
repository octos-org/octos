# UPCR-2026-R0654F56F — Session adapter cleanup

Status: proposed
PR: [#3462](https://github.com/octos-org/octos/pull/3462)

## Decision record

The two handshake builders now construct the empty `unsupported` list directly.
The exported `UI_PROTOCOL_FIRST_SERVER_UNSUPPORTED_METHODS` list is empty.
Both builders still serialize `unsupported: []`. Four handshake outputs from
`2154fd1c1` and `44a1c0fee` matched byte for byte (11,007 bytes in total).

`session/status.get` and `session/tasks.list` continue to dispatch through
`SessionQueryService`. The removed HTTP wrappers had no registered routes.
The removed ledger helpers were unused test conveniences. Runtime event appends,
error codes and replay semantics retain their existing behavior. Clients can
use the existing protocol version without a migration.

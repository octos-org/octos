# UPCR-2026-R00E2A22A — Bound peer permissions on open and reconnect

Status: proposed in [#3454](https://github.com/octos-org/octos/pull/3454).

A new peer inherits the saved permission selection of the session that staged it.
A new host request context inherits its host peer’s selection. The binding
records the parent identity and profile together with the initial selection.
An older binding without a snapshot resolves its recorded parent in that profile.

An explicit session selection takes precedence on reconnect. Terminal peers,
persistent terminal goals and ACP sessions retain their saved selection when
opened again. An explicit terminal permission change still applies through the
existing permission update method.

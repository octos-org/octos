# UPCR-2026-RAE5BDD62 — Session authority for external specialists

Status: proposed

## Decision record

An external review specialist receives its caller's workspace, session scope,
effective permissions, sandbox and tool limits. The host asks a trusted
adapter for an executor bound to those limits before it starts the specialist.
An adapter can also decline a grant. The supervisor then records a failed
specialist and reports the reason through the existing review workflow.

Generic MCP transports and raw CLI processes cannot enforce a scoped session
grant on their own. A host embedding a permission-aware MCP adapter can bind
each dispatch locally. The same admission rule applies to external workers
created through the spawn tool. Session authority stays in the host adapter;
the remote tool's argument schema is unchanged.

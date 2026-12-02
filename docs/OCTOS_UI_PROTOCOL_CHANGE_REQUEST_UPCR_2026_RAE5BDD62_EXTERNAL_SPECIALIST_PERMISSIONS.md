# UPCR-2026-RAE5BDD62 — Session authority for external specialists

Status: proposed

## Decision record

An external review specialist receives its caller's workspace, session scope,
effective permissions, sandbox and tool limits. The host asks a trusted
adapter for an executor bound to those limits before it starts the specialist.
An adapter can also decline a grant. The supervisor then records a failed
specialist and reports the reason through the existing review workflow.

Every native code-review turn supplies an explicit list of its model-visible
tools, including a full-access session with no filesystem scope. The list
reflects the profile, runtime and any durable host tool selection. A raw CLI
process or built-in HTTP/stdio MCP backend cannot bind that list, so these
external specialists are unavailable for review until a permission-aware
adapter is configured. In-process native reviewers remain available.

Spawn workers also require a backend that can bind their caller's limits.
Session authority stays in the host adapter. The remote tool's argument
schema remains compatible. The administrative `/api/swarm/dispatch` endpoint
has no calling session and uses its separate operator dispatch policy.

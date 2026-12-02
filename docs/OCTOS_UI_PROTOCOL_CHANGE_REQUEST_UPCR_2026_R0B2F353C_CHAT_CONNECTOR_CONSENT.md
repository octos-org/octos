# UPCR-2026-R0B2F353C — Use a connector in one Chat

Status: proposed

Task: T-0788 (N20b), following T-0784

Related contracts: [MCP connector management](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_062_MCP_CONNECTOR_MANAGEMENT.md), [Chat workspaces](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_R1EFC56A3_CHAT_WORKSPACE.md)

A connected SQLite service reported six tools in a Chat whose runtime allowed none. Switching to Code let the model answer the question with real SQL. This change lets a person choose one connector in one Chat and review each tool call. A fresh or upgraded installation starts with every connector off in every Chat.

## Negotiation and ownership

Negotiate `mcp.chat_consent.v1` on a person-facing OUP connection. Resolve the profile from authenticated connection scope and the canonical, live Chat record. A topic, an external session, an ordinary Code session and another profile cannot address this authority. The capability also requires interactive approval support. Without negotiation the existing Chat restriction applies, including when a session already has grants. Code retains its existing tool policy. Filesystem permissions and connector service configuration do not enable a Chat grant.

## Commands

| Surface | Contract |
| --- | --- |
| `mcp/status/list` | When negotiated for a Chat, each eligible server row has `chat_access: {enabled, always_allowed_tools: string[]}`. The row's `id` must be a persisted connector ID. The ID must identify exactly one configured management row, counting disabled, failed and legacy rows. Ambiguous IDs and name-only entries expose no Chat access or tools. Other profiles, sessions and secrets are absent from this projection. |
| `mcp/chat/set_access` | Accept `{session_id, connector_id, enabled}`. An enable requires a configured, profile-enabled connector. Return its server-confirmed access projection with both IDs. Repeating a request preserves the current state. Turning it off removes every remembered tool for this Chat and connector. |
| `mcp/chat/forget_tool` | Accept `{session_id, connector_id, tool_name}`. Remove that tool's remembered grant for this Chat and return the current access projection. The next call requires approval. |
| `approval/requested` | Use the existing request ID, turn, title and body. The typed details have `kind: "mcp_tool"` and `mcp_tool: {connector_id, tool_name, arguments}`. Arguments are the application payload that will be sent. Connector commands, environment, headers and OAuth credentials are never part of this projection. |
| `approval/respond` | Deny or approve once, or approve with `approval_scope: "chat_connector_tool"`. Resolve the provider, tool and grant incarnation from that pending request. Scopes for a turn, a session or an unqualified tool are invalid for this kind. A remembered grant applies to the exact remote tool name on that connector only. |

The Web client checks the advertised feature, method and session-scoped projection before showing an editable switch. It waits for the response and rereads state after a reconnect. The approval card shows the connector, tool and JSON arguments before offering **Allow once**, **Always allow this tool**, or **Deny**. The status view lets the user forget a tool. Older clients and clients unable to render this approval execute no connector calls in Chat.

## Storage, admission and revocation

Store consent in private server-owned state, outside user-editable Chat folders and profile configuration payloads. Key entries by resolved profile, canonical Chat key and stable connector ID. Each enabled entry has an opaque incarnation and a set of exact tool names. An absent entry or storage error confers no access. Assign a new incarnation after revoke and re-enable. Compare it on approval and immediately before sending a request. Discarding an old pending approval must also discard its ability to write a remembered grant. Stopping the turn ends its approval wait. Before dispatch, a stopped turn must return without sending the tool request, even if approval arrives concurrently.

The runtime retains MCP origin and discovery-time stable ID with the transport that actually owns each tool. Never authorize by looking up a display name or by joining a bare tool name with a profile status list. Filter the session and per-turn registries, and validate the actual inner dispatch reached by direct calls or tool discovery. An old registry or a previously returned tool object cannot skip the dispatch check. Acquiring permission to send and revoking permission must be ordered so a completed revoke rejects every call still waiting to send.

Turning off a Chat grant revokes just that entry. Disabling or deleting a profile connector revokes its grants across Chats, invalidates cached discovery and retires its queued approvals. Re-enabling starts closed. Removing a Chat removes its grants. Changing the transport endpoint or stdio allowlist entry also revokes grants before the new service is used. A display-name edit alone keeps a stable ID. After refresh or reconnect, tools newly advertised by the service require approval. A replacement created under the same name has a fresh ID. For calls already handed to MCP, request cancellation when supported and report whether cancellation was requested or completion was observed. A revoke cannot establish that remote side effects were undone.

## Compatibility and validation

No backfill grants access. Old records and downgraded readers continue with the default closed. Existing OAuth and stdio configuration stay profile-scoped. Scope the release after v2.1.0. Before landing the implementation, review this UPCR, update the specification and verify capability negotiation for both older and current clients.

Use the real SQLite service and its invocation log to distinguish a model's reply from a tool call. Check a closed Chat, approved reads, a separately denied write, tool-specific remembering and forgetting, a different Chat and profile, restart, refresh, revoke while waiting, disable and same-name recreation. The refused write must leave the source database unchanged. Check the Chat switch, approval card and older-Core fallback in English and Chinese on desktop and at 390 px.

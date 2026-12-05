# UPCR-2026-RC02A0D4B — Workspace approval rules

Status: accepted
PR: [#3766](https://github.com/octos-org/octos/pull/3766)

A workspace owner can preview, save and remove persistent rules for a resource. Clients discover `approval.resource_rules.v1` and the individual methods during the handshake. Offer the capability only on connections and execution modes where Core can enforce these decisions. A client without it continues using ordinary `approval/respond`.

Managed approval mode is off by default in existing and new workspaces. An authenticated owner reads the bound workspace’s mode and revision with `workspace/approval_mode/get`, and explicitly changes it with `workspace/approval_mode/set` and the expected revision. Only an opened, managed workspace advertises `approval.resource_rules.v1`. Its executor disables opaque tools, including text-only shell and exec calls. Disabling the mode retains the rules and suspends their effect. Each mode change invalidates outstanding rule previews.

## Scope and methods

Core resolves the authenticated owner, current account generation, profile and workspace from the connection and its open session. A client-supplied workspace ID is a precondition. An ambiguous bare session ID requires an explicit opened binding. Every method rechecks access. External clients, shared links and a reader of a transcript cannot change workspace policy.

| Method | Request and result |
| --- | --- |
| `approval/rules/list` | Send `session_id`. Return `workspace_id`, `workspace_label`, opaque `revision`, `permission_mode`, `can_manage`, `rules` and nullable `next_cursor`. A next-page request includes its cursor, workspace ID and revision. Each rule includes its ID and revision, operation, selector, decision, summary, source, effective status and reason. |
| `approval/rules/preview` | Send `session_id`, `workspace_id`, `expected_revision` and `intent`. Create takes a rule, update takes a rule ID and replacement, delete takes a rule ID. An approval-card intent takes a pending approval ID and a server-offered scope ID. Return the workspace ID, revision, before/after decision, summary, overlaps, shadowing rule IDs, remaining conditions, `can_apply` and a nullable `preview_token`. Preview makes no durable change. |
| `approval/rules/apply` | Send the session and workspace IDs, expected revision, preview token and `idempotency_key`. Apply the exact previewed settings change as one transaction and return `workspace_id`, new `revision`, `rule_id`, `action` and the same idempotency key. Delete uses this method. |
| `approval/respond` with `rule_commit` | For an eligible pending request, send an ordinary one-time approval with the workspace ID, expected revision, approval-bound preview token and idempotency key. Commit the decision and new rule together before unblocking the tool. Return the ordinary result plus `rule_receipt` for the create. Without the extension the existing response retains its behavior. |

A preview token expires and binds the authenticated owner, open workspace, revision and normalized intent. Recheck these at commit, including that a card is still pending and can be remembered. An identical retry returns the stored receipt. Reusing its key for another change fails. A stale revision, expired preview or loss of authority returns a typed error such as `revision_conflict`, `preview_expired` or `permission_denied`, with neither side effect. Persist the revision, mutation and receipt together outside agent-writable workspace files.

## Matching and execution

- A path selector carries a workspace-relative `value` and scope `exact` or `subtree` for one of read, write or delete. Match path components and validate the resolved target at use, including parents for new files and both ends of a replacement.
- A command selector carries a supported executable, an argument vector and scope `argv_prefix` for execute. Match the verified program and parsed arguments. An opaque shell string, wrapper or unbounded argument tail cannot authorize its effects.
- A domain selector carries a normalized HTTPS host and port, with scope `exact` or `subdomains` for read or write. The latter matches one additional DNS label. Check each destination, including redirects, under existing DNS and network policy.
- Evaluate the full set of effects before execution. Hard limits and matching denies take precedence. Mandatory one-time approvals always require a person. Ask takes precedence over allow. An allow can resolve only an otherwise rememberable prompt with all effects covered. Reevaluate queued work with the active revision. Unverifiable effects cannot receive permission from a rule.
- Reaching 50 files for deletion within the operation or turn requires one confirmation of the complete manifest. Changed targets need a new confirmation. A one-time request cannot offer a persistent scope or accept a rule commit.
- Approval cards advertise eligible choices in `typed_details.resource_rules` with `can_persist`, `scopes` and `narrowest_scope`. For a bulk delete return the count and manifest. Ordinary approvals and their existing session-scope choices remain compatible.

## Verification and rollout

Use an isolated Core with two workspaces and separate authenticated connections. Compare the settings store before and after preview, save and restart, observe the next matching approval and a nonmatching control, then remove the rule and repeat. Check revision races, retries, ownership, one-time approvals and all-or-nothing card responses. Advertise the feature after these checks pass. Existing clients can continue to answer a single prompt throughout rollout. [Web client contract](https://github.com/octos-org/octoscode-web/pull/624)

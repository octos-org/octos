# UPCR-2026-R8E794D1E — Return one public text field to the originating MCP call

Status: proposed

## Decision requested

Allow an interactive OUP client to review a named MCP connector's request for a single non-sensitive string, then answer, decline, or dismiss it. A local Paper Board connector demonstrates the compatibility gap: its `n136_label` call returns a plain-text hint to Octos 2.1.0 (MCP client capabilities `{}`). With a form-capable control client the same connector asks for `label`, receives `blue` or a cancellation, and completes its original tool call. An ordinary tool result remains ordinary text.

## Negotiation and field policy

Use the opt-in OUP feature `mcp.elicitation.form_text.v1` and the supported method `mcp/elicitation/respond`. Both peers must negotiate it for the connection that originated the interactive turn. Ledger-only turns, unattended work, explicitly restricted host connections and clients without this feature retain existing MCP negotiation. Existing tool admission, sandbox, connector configuration, cancellation and approval checks still apply.

For an operator-reviewed stdio connector/tool, bind the permitted field and its public purpose to the deployment's connector configuration. The first implementation accepts a single required string with an optional title, displayed as plain text; a missing MCP mode defaults to form. Match the configured field and reviewed prompt before displaying anything. Reject unsupported schema constraints rather than silently dropping them. A connector's choice of a key such as `label` alone cannot authorize collection. Do not add a public configuration mutation. URL mode, HTML, file access, network operations and sensitive input are outside the proposal.

Only an eligible, call-scoped MCP connection advertises `{"elicitation":{"form":{}}}` during initialization. The server issues `elicitation/create` only after this handshake. There is no corresponding server capability bit. On a connection without a provable association between the child request and a single active parent call, do not offer this facility. An already-initialized legacy connection keeps its original capabilities.

A fresh stdio process is appropriate only for tools the operator has reviewed for isolated invocation. A tool that relies on existing process state keeps its shared connection. Opening the isolated connection must never dispatch the tool a second time or retry an uncertain invocation.

## OUP frames

On the owning connection send `mcp/elicitation/requested` with the following params:

```json
{"profile_id":"p1","session_id":"s1","turn_id":"t1","request_id":"req-A","connector_id":"paper_board","connector_name":"Paper Board","message":"Choose a label for the paper sample","field":{"name":"label","title":"Sample label","type":"string","required":true}}
```

`mcp/elicitation/respond` takes the same profile, session, turn and request coordinates plus one of the following actions:

```json
{"action":"accept","content":{"label":"blue"}}
```

```json
{"action":"cancel"}
```

An explicit refusal uses `{"action":"decline"}`. The two actions carrying no field omit `content`. An accepted response contains exactly the declared field and a nonblank string. Missing, unexpected or wrong-typed values produce invalid params without consuming an otherwise authorized pending request. A successful reply contains `request_id` and `status` (`submitted`, `declined` or `cancelled`). The connector still owns its final tool result. Send `mcp/elicitation/closed` to the owner with the four coordinates and a reason (including `submitted`, `declined`, `cancelled` or `unavailable`). These events are ephemeral. Submitted text is delivered on the original MCP response channel; never project it to sibling listeners, replay it as pending or automatically start a new turn.

## Ownership and termination

The server creates an opaque one-use handle and associates the admitted principal/connection, resolved profile, session, turn, tool invocation, connector identity and transport generation with the original typed MCP request ID and responder. These facts belong to the server. Neither the OUP envelope ID nor a client-supplied connector name identifies that responder. A fresh connector may reuse the same wire ID. Keep that ID's string/integer type intact.

Validate ownership before revealing the pending state or validating the answer. Atomically claim one terminal outcome. Wrong scope, other connection, late and repeated replies get the same unavailable error (`data.kind = elicitation_unavailable`) with no MCP write; a wrong-scope attempt leaves the owner's request usable. Once delivery is uncertain, retire the handle and do not replay to a new connection. Cap pending work and field/message sizes and honor the original tool deadline.

| Event | Original MCP request | OUP behavior |
| --- | --- | --- |
| User submits, declines or dismisses | One matching result on its original channel | Close the original view |
| View switches away | Owning client releases each pending handle with its original coordinates and no content | Remove the old form and release any in-flight notification for that old view |
| Client disconnects, turn ends, timeout or connector grant is revoked | If the original request is still writable, complete with `cancel` and no user content | Retire it even if the owner is gone |
| Connector exits or withdraws its own request | No response to the dead or withdrawn request | Close the form; preserve the original call's actual failure/interruption |
| No owning client, no capability or no reviewed field | Retain legacy negotiation; reject unsolicited/unsupported requests | No form; preserve any connector-supplied text |

An explicit form cancellation is a result on the server-originated request. A Core-initiated cancellation notification for the parent `tools/call` names the client-originated ID. Do not interchange these directions.

## Review and rollout

Two concurrent Paper Board processes both sent the string request ID `form-1` for the integer tool call ID `1`. In an isolated Rust client using rmcp 2.1.0, the first received a single accepted value after two concurrent submissions. The second received only a cancellation. Independently, decoding and re-encoding a schema through the same SDK discarded a string `pattern`. Validate the original form parameters before that conversion. Keep withdrawal and the final write on the same transport generation so a queued answer cannot be delivered after the request is retired.

Review the provenance of the configured public field, parent-call binding on stdio, and who may consume the pending handle. Test accepted/cancelled Paper Board wire frames, old and mixed versions, withdrawal, owner disconnect, connector exit, interrupted turns, malformed answers and duplicate responses. Verify the normal user entry point with two independent sessions. Update the protocol catalog, wire types and fixtures on acceptance. Clients that do not implement input keep the existing text fallback, including the TUI.

References: [MCP form elicitation](https://modelcontextprotocol.io/specification/2025-11-25/client/elicitation), [MCP request IDs](https://modelcontextprotocol.io/specification/2025-11-25/basic), [MCP cancellation](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation), [OUP change control](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md#41-change-control).

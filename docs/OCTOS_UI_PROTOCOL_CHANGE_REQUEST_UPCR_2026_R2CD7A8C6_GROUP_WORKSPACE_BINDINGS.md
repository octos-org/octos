# UPCR-2026-R2CD7A8C6 — Bind an IM group to a workspace

Status: proposed, pending integration with the accepted N101 private notification contract.
Task: N117 / T-0943.

## Decision record

A workspace owner can connect a Telegram or Feishu group to a workspace and give named members permission to dispatch work. An addressed message from a dispatcher starts a turn attributed to that person. Viewers can follow replies in the group. Platform group membership determines who can read those replies. Only the binding owner receives approval requests, in a verified private conversation.

The existing bridge binds one person in a private conversation to an existing Chat. Its turn service verifies that the target belongs to that profile and is a Chat. Binding an arbitrary existing Code session would expose a transcript the group did not create. The proposed group target has a dedicated conversation in the owner's selected workspace. Core resolves the workspace identity and enforces the external tool and approval limits on every admitted turn. It keeps the current private Chat checks intact. [Private binding and admission](../crates/octos-cli/src/api/ui_protocol_external_turns.rs) · [Bridge and approvals](../crates/octos-cli/src/api/ui_protocol_im_bridge.rs)

## Management over an authenticated connection

Proposed feature `im.group_bindings.v1`. Clients discover each supported method separately. The management service resolves the owner's active session reference to its profile and canonical workspace. Restricted, shared-read and peer connections cannot manage bindings. The owner selects a verified N101 private destination for their own platform account. A group ID typed in a browser is insufficient proof of control. [N101 proposal](https://github.com/octos-org/octos/pull/3467)

| Method | Request and result |
| --- | --- |
| `im/group_binding/list` | Takes `session_ref` and an optional opaque cursor. Returns only the current owner's workspace bindings, revision, group label and platform, private destination label, member roles, eligible owner destinations, and any verified pending pairing owned by this connection's principal. Cursors are scoped to owner, workspace and list revision. |
| `im/group_binding/pair` | Takes the workspace session reference, owner destination ID and idempotency key. Returns a short-lived single-use challenge, pairing ID and expiry. The owner addresses the paired bot with the challenge in the intended group. The verified provider sender must match the owner's private identity. Core records the observed bot, tenant, group ID and label. The next list shows the group for confirmation. A pairing message never starts a turn. |
| `im/group_binding/set` | Creates with a verified pairing ID or updates by binding ID. Carries the complete member roster, expected revision and idempotency key. Core rechecks the owner's workspace, private destination and pairing or binding in one transaction. Returns binding ID, new revision and canonical roster. The provider group identity is unique per bot and tenant. Moving it to another workspace requires explicit revocation and fresh pairing. |
| `im/group_binding/revoke` | Takes the session reference, binding ID, expected revision and idempotency key. Returns a tombstone and new revision. Pending admissions, future replies and pending owner deliveries recheck that revision. Repeated calls with the same key return the original receipt. |

For example, after pairing, the owner can submit this create request. Member IDs are opaque strings scoped to the paired provider installation. Telegram numeric IDs travel as decimal strings in the Web management API.

```json
{
  "session_ref": "ref-reports",
  "pairing_id": "pair-7",
  "expected_revision": "r4",
  "idempotency_key": "request-19",
  "members": [
    {"sender_id": "10001", "role": "dispatch"},
    {"sender_id": "10002", "role": "view"}
  ]
}
```

The list revision covers the whole workspace binding collection; every successful create, update or revoke advances it. The binding ID stays stable until revocation. A stale revision returns a conflict without applying a partial roster. The Web form preserves the user's edits, reloads the current roster and asks them to review it before saving again. A timeout permits replay with the original idempotency key. Reusing the key with different input fails. Responses distinguish pending pairing, expired pairing, conflict and unavailable private delivery. An inaccessible object receives the same response as an unknown one. Requests, member counts, pages and pending challenges have server-side size and lifetime bounds. A loss of the accepted storage or identity source pauses admission.

## Inbound messages and group replies

1. The adapter verifies a new, original text message from a human in a group and a mention of the receiving bot in that message. Telegram uses the message's own mention entity and its UTF-16 bounds against the bot's verified username, or a text mention naming its ID. Feishu verifies the signed event, application and tenant, then matches an entry in the message's mentions and its text placeholder to the bot's open ID. Ordinary messages, quotes, forwarded mentions, edits, bot messages, anonymous senders and mentions of another account start no work. Ambient traffic receives no reply. [Telegram message entities](https://core.telegram.org/bots/api#messageentity) · [Feishu message events](https://open.feishu.cn/document/server-docs/im-v1/message/events/receive) · [Lark event types](https://github.com/larksuite/oapi-sdk-go/blob/v3_main/service/im/v1/model.go)
2. Core looks up the exact provider, installation, tenant and group and checks the verified sender against the active roster. For a viewer or unlisted sender, allow at most one generic denial in a rolling 60-second window per provider installation, tenant, group and verified sender. Reserve the window atomically before delivery and preserve it over restart. Record the message decision so retries cannot start another window or send another reply. Suppress excess replies silently. A denial omits the member list, workspace identity and private conversation link. Unbound groups reveal no binding details. Pairing and dispatch are distinct operations.
3. Core binds the group conversation and, where supplied, its platform topic to the verified workspace root. It uses a separate transcript for each binding and topic. Missing or replaced roots cause refusal. Persist the binding revision, sender ID, platform message ID and optional display label with the admitted turn. Treat the label as display text. Web restore and audit show the recorded sender. The existing host-owned `turn/start.origin` remains reserved for its existing callers. [Turn provenance](../crates/octos-core/src/ui_protocol.rs)
4. Durably claim the original provider event before admission. Use stable bot, tenant, group and message identity across retries, restarts and binding revisions. Persist the target turn ID and original binding generation with the claim. Reconcile an uncertain admission by that turn ID. A delivery predating a fresh binding cannot be reinterpreted as a new dispatch. Serialize admission with membership changes, and recheck queued work immediately before execution. Role removal prevents new dispatch and suppresses pending group writes that depended on the old grant.
5. Reply to the originating group message or topic. Group-visible replies can describe that group's request, its status and a result intended for the group. Every person in the platform group can read them. Default to a completion summary and an authenticated workspace link when the result contains workspace-only material. Group membership grants no Web, file or transcript access. Approval details, private messages, roster entries and credentials stay out of group replies and logs. Unrelated private sessions never enter the group conversation.

For a group turn, propose an optional server-produced `im_sender` on the turn-start projection and on that same turn in history and hydration. For example, `{"binding_id":"gb-7","platform":"feishu","sender_id":"ou_member","display_label":"Lin"}` identifies one participant inside the binding. The ledger retains the verified installation and tenant. The control-plane API accepts no client-supplied sender on `turn/start`. Older clients can ignore the optional field. A display label may change or coincide with another person's; role checks use the scoped stable ID.

## Web entry

Workspace settings offers **Group bindings** when the active connection can list them. The owner pairs a group using their verified private destination, checks its displayed group name, platform and ID, and assigns each stable member ID either dispatch or view access. Saving or revoking waits for a Core receipt. The screen identifies the private recipient for approvals and makes clear that group replies are visible to the whole group. On reconnect it reloads Core's revision. History shows the sender beside each admitted group request.

## Approval delivery

Core admits a group turn into a dedicated session under the binding owner's profile. The sender's group identity is attribution for that turn. It grants no approval authority. An approval eligible for N101 is a pending approval of the dedicated session, owned by its server-side turn. The N101 observer and link resolver continue to reject approvals held by external connections or host routes. Platform topics keep separate transcripts through distinct dedicated session references. A non-default OUP topic cannot be used as an N101 source under the existing observer. [N101 observation](https://github.com/octos-org/octos/blob/046b9afa24818acc0068b794b57ea04409c24740/crates/octos-cli/src/api/notification_events.rs#L168-L210) · [N101 link resolution](https://github.com/octos-org/octos/blob/046b9afa24818acc0068b794b57ea04409c24740/crates/octos-cli/src/api/ui_protocol_notifications.rs#L328-L410)

Resolve the binding owner's verified private destination for each approval. Use its opaque N101 `destination_id` and the originating approval event’s opaque event ID. The N101 link resolves the still-pending source; a decision made through that link carries `notification_event_id` so expiry and consumption are checked atomically. Preserve N101 deduplication across restart. Approvals owned by an external connection remain with that connection and cannot be redirected through a group binding. Bind the notification to the exact workspace, group conversation, turn, approval and binding generation. Recheck the owner, live destination, active binding, pending approval and turn when resolving a link or handling a supported private response. An IM response can authorize only the current request. High-risk or unclassified approvals follow the existing authenticated Web path. If the private destination disappears, the owner can see the delivery failure in Web and the turn remains subject to the normal approval timeout.

A group callback and an approval attempt by a dispatcher or viewer leave the request pending. Removing or reassigning the binding invalidates outstanding delivery authority. The owner's other private Chat is a delivery address only; the group turn owns its own pending approval. Existing Telegram buttons currently check the private binding's session and Feishu's private adapter replies to a parent message. Implementation must use the accepted N101 private delivery path and resolve the originating turn independently of the private delivery chat. [Telegram adapter](../crates/octos-cli/src/api/ui_protocol_im_telegram.rs) · [Feishu adapter](../crates/octos-cli/src/api/ui_protocol_im_feishu.rs)

## Verification and rollout

| Exercise through the running adapters | Required observation |
| --- | --- |
| Send ordinary group text, mention a different bot, then have a dispatcher address this bot. Redeliver that message and restart. | Ambient messages remain silent. One turn and one reply reach the original group or topic. Restored history identifies the verified dispatcher. |
| Have a viewer and an unlisted member address the bot. Remove a dispatcher while an earlier request awaits admission. | Repeated mentions and duplicate deliveries from the same sender within 60 seconds produce at most one generic denial, including across restart. A different sender has a separate window. No unauthorized turn or private information appears. The removed member cannot dispatch queued work. |
| Use two groups, workspaces and private owners; require approval in one group turn. | Only its owner receives the private request. The other owner and any group response cannot consume it. One valid private decision, or authenticated Web decision, consumes the original approval once. |
| Attempt to use N101 for an externally owned or host-routed approval. | No new private notification or group decision is created. The pending approval retains its existing owner. |
| Edit a roster in two browser tabs, revoke the binding, then deliver an old group message or notification. | The second stale edit preserves its input and receives a conflict. Revocation prevents new turns and approval consumption under the old binding. |
| Open settings as the workspace owner, a restricted client and against an older Core. | Only an eligible owner can change the roster. The legacy private route still works. New methods are called only when advertised. |

Use local fake Telegram and Feishu services with the actual adapters and durable stores. Verify two workspaces, the owner private route and permission limits against the running Core before enabling Web management. Security review covers group pairing, provenance, membership revocation, conversation isolation, and owner-only approval delivery. Verify N101 destination lookup and `notification_event_id` on the running implementation before shipping.

# UPCR-2026-R690B077F — Telegram approval buttons for `serve.im` (no protocol change)

Status: proposed
PR: #3379

## Decision record

T-0690 (`docs/IM_REMOTE_CONTROL.md` §15) renders a pending OUP tool approval
as Telegram inline buttons with one-time nonces: a press answers the
SAME `approval/respond` call the in-app button would have made, over the
bridge's ledger-only connection. Every refusal is fail-closed: unknown or
replayed nonces, the wrong sender, a press from another chat or against
another session (rejected WITHOUT touching the original entry — alan0x r2),
an expired approval (its TTL), and an approval whose turn already ended.

Nothing on the wire changes:

- No method, params, result, error code, message, `data`, capability,
  feature token or event shape is added, removed or altered. The buttons
  are Telegram Bot API surfaces (inline keyboard + callback query), and the
  decision travels the EXISTING `approval/respond` semantics with the same
  scope/nonce the server already issued.
- `api/ui_protocol_im_telegram.rs` additionally subscribes to callback
  queries, answers them, and edits the button message to its terminal text;
  `api/ui_protocol_im_bridge.rs` projects a pending approval to buttons,
  validates the nonce, and invalidates only approvals that are expired or
  ended on their own binding.
- No raw chat/sender id, approval payload beyond the decision, or server
  internals cross to Telegram beyond the button text the chat already saw.

Cite this record elsewhere as `UPCR-2026-R690B077F`.

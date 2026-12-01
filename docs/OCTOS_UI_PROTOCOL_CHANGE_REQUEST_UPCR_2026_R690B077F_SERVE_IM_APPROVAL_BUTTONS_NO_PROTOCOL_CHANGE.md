# UPCR-2026-R690B077F — Telegram private-chat approval buttons for `serve.im`

Status: proposed in #3379

## Decision record

The Telegram bridge implements the approval flow in §8 of [IM remote control](IM_REMOTE_CONTROL.md). It consumes the existing typed approval event on its server-owned external connection. The existing protocol methods, error codes, event shapes and ownership rules continue to apply.

A private chat receives inline buttons for pending approvals with a server-classified low or medium risk. Other risks receive directions to the PWA. The callback carries a one-time nonce and a decision. The server maps that nonce to the approval UUID, bound chat, session and turn. Edits use the message ID returned when Telegram accepted the keyboard.

The bridge verifies the sender, chat membership, current turn, owning connection and pending approval before answering with one-decision scope. The button expires ten minutes after the ledger recorded the request. A callback from another binding leaves the original button usable. Cancellation and revocation retire the keyboard. If the server cannot confirm a decision, the bridge reports uncertainty and preserves a pending button. If Telegram loses the callback acknowledgement, the bridge rechecks server state before sending a notice.

The Telegram Bot API handles the keyboard, edits and callback acknowledgements. Feishu retains its existing private-message transport.

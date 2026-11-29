# UPCR-2026-RADF759C2 — Feishu private messages for serve-owned Chats

Status: proposed
PR: TBD

## Decision record

A `serve.im` entry can bind one Feishu user and private chat to an existing Octos Chat. The Feishu endpoint verifies and decrypts callbacks on a dedicated loopback listener. The application replies through the Feishu Open API. Both operations use Feishu's wire format. The existing external-turn service enforces the same Chat and profile binding as it does for Telegram.

The OUP method inventory, payloads, permissions and feature advertisements are unchanged. Telegram retains its numeric configuration and durable turn-id encoding. The Feishu design and configuration example are in [IM remote control §16](IM_REMOTE_CONTROL.md#16-飞书私聊n25).

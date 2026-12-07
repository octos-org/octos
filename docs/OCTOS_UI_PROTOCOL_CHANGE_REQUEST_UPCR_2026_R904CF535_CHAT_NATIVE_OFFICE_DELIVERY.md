# UPCR-2026-R904CF535 — Native Office downloads in writable Chat

Status: proposed

## Decision record

A Chat requesting a downloadable workbook, document or slide deck can use the bundled Office renderer in process. Chat tool discovery respects the existing per-session write permission and tool policy. Only new files directly in the scoped Chat root can be published. Keep images and external plugin executables outside this path. Successful generation gives the model a filename to pass to the existing `send_file` tool. Only successful delivery creates an attachment. For a requested format that cannot be produced, ask the user before changing formats.

## Protocol compatibility and verification

The UI observes the existing tool progress and attachment events, in the same order and shape. There are no added RPC methods, feature bits or client changes. Existing read-only Chat behavior and Code tool admission are preserved. The transport change supplies format and permissions guidance when constructing a Chat turn.

The Chat workspace regression exercises registration and permission boundaries. Five isolated real-model sessions covered explicit XLSX delivery, an ambiguous table, read-only denial and the unavailable PDF renderer; three delivered files were downloaded again after reopening the conversation.

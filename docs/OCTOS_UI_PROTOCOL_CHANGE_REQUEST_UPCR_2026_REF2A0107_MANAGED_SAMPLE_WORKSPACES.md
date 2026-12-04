# UPCR-2026-REF2A0107 — Managed sample sessions

Status: proposed

## Decision record

A new user wants to try the meeting notes and repository tour templates before choosing a folder. The web app supplies six small example files. Core owns their directory and its lifetime. An ordinary Code session may point at a user's project, so deleting that session must continue to preserve its workspace. A Chat workspace is reserved to its own chat.

## Prepare a sample

An authenticated local solo operator may call `session/sample/prepare` if the server advertises it together with `session/delete`. The request takes an optional `profile_id`, `work_mode` (chat or code), and `files`. The profile must be in the operator's scope. With no supplied profile, resolve the operator's default configured profile without inspecting a user folder. If setup is incomplete or the choice is ambiguous, return a setup error without creating anything. An unnegotiated method or unavailable mode is refused. Preparing a sample starts no model turn and uses no network.

The six keys in `files` are exactly `invoice.txt`, `expenses.csv`, `meeting.md`, `ledger/README.md`, `ledger/ledger.py`, and `ledger/report.py`. Each value is UTF-8 text, at most 8 KiB. Core selects all destination names from this fixed manifest, creates an empty private folder of its own and writes regular files. The caller cannot specify a destination folder, session ID, command or repository URL. Seeding the Python example never runs it.

Core keeps at most one sample per authorized profile and mode. Concurrent prepares and retries return the same recorded sample, including after a disconnect or server restart. Return only after all files and the sample session record are ready. Subsequent prepares preserve edits and do not reseed missing files. Initialization failures clean up only unpublished instance-owned state and leave a retry possible. An unavailable existing directory gives an error, never a replacement binding.

The response contains the profile-qualified API `session_id`, `profile_id`, `work_mode`, and server-assigned `workspace_root`. The client checks profile and mode before opening it with ordinary `session/open`. Core creates it read-only with network denied, independent of a user's new-session defaults. A reopened sample retains its current permission policy. The session appears in the normal catalog with an initial sample title. Both modes use the owned Chat workspace isolation, including the scoped file tools. A Code sample is listed and opened in Code mode and supports reading and explaining the example repository. Only the owner session may select that managed workspace.

## Delete

The existing authorized, confirmed `session/delete` operation deletes a sample’s own directory, outputs, transcript and managed record. It refuses an active sample and serializes deletion with open/prepare. Cleanup is derived solely from the server's durable ownership record under its private base. It never accepts a client deletion path, follows a replacement link, or treats a title or prefix as proof of ownership. Keep the record on failure so retry resumes safely. After successful deletion, a prepare creates a fresh sample. Browsers need no durable sample inventory.

## Compatibility and acceptance

Older servers omit the method and continue to support their ordinary Chat and Code flows. Register and advertise the method only after the ownership and cleanup paths work. Verify on Linux and macOS with an unrelated project and marker file next to the managed base. Exercise both modes, concurrent retries, refresh and Core restart, edits, malformed or incomplete manifests, a failing seed, a refused deletion, authorized deletion and recreation. Verify the unrelated project remains byte-identical and that ordinary Code deletion still preserves its files. Validate the web template drafts, the existing confirmation and cancellation flow, and the absence of model turns until Send.

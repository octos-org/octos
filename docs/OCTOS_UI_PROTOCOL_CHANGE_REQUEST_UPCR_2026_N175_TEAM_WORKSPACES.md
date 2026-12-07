# UPCR-2026-N175 — Team Workspaces Slice 1: Membership, Invitations, Scoped Access & Revocation

Status: proposed (implements `octoscode-web/docs/team-workspaces.md` slice 1)

Opt-in deployment-scoped team workspaces (`OCTOS_TEAM_WORKSPACES=1`, disabled in `--solo` and legacy deployments). Existing solo installs remain unaffected and never advertise team capabilities.

## Capability discovery

- Core advertises feature `team.workspaces.v1` in `capabilities.supported_features` and the `team/*` methods below in `capabilities.supported_methods` only on authenticated non-stdio, non-external WebSocket connections when team workspaces are enabled (`OCTOS_TEAM_WORKSPACES=1`, not `--solo`).
- Disabling the opt-in suspends shared access while preserving `{data_dir}/team-workspaces/` on disk; personal routes never mount team roots.

## Identity, storage, and grants

- **Storage**: `{data_dir}/team-workspaces/team.sqlite` (`0o600`, `O_NOFOLLOW`, `PRAGMA secure_delete=ON`, `IMMEDIATE` transactions) and empty managed roots under `{data_dir}/team-workspaces/roots/<workspace_id>/`.
- **Membership**: at most one active membership per `(tenant_id, user_id, account_created_ms)` with immutable `membership_id` (`mem_<uuid>`) and monotonic `revision`. Deleting and recreating an account with the same email never restores grants.
- **Workspace grants**: keyed by `(membership_id, workspace_id)` with `seat` (`"editor"` | `"reviewer"`) and `revision`. Team owner holds full access to all team workspaces; joining requires a named account (bootstrap admin token may only designate the named owner).
- **Invitations**: Core stores only the SHA-256 digest of the single-use secret token, recipient email, workspace, seat, expiry, and issuer `membership_id`. Resending revokes any prior open invitation for `(email, workspace_id)`. Raw tokens are never logged.

## Wire methods and notifications

| Method | Caller | Parameters | Result |
| --- | --- | --- | --- |
| `team/owner/set` | Deployment Admin | `user_id` | `{ membership_id, user_id, email, revision }` |
| `team/workspace/create` | Owner | `label` | `{ workspace_id, label, root, created_at }` |
| `team/workspace/list` | Authenticated | `{}` | `{ workspaces: [{ workspace_id, label, seat, revision, root }] }` |
| `team/invitation/create` | Owner | `email`, `workspace_id`, `seat`, `expires_in_secs?` | `{ invitation_id, token, workspace_id, workspace_label, email, seat, expires_at }` |
| `team/invitation/preview` | Named account | `token` | `{ state: "open"\|"accepted"\|"expired"\|"revoked"\|"wrong_account", workspace_label?, seat?, expires_at? }` |
| `team/invitation/accept` | Named account | `token` | `{ membership_id, workspace_id, workspace_label, seat }` |
| `team/invitation/revoke` | Owner | `invitation_id` | `{ invitation_id, state: "revoked" }` |
| `team/roster/get` | Owner | `{}` | `{ tenant_id, owner_member_id, members, pending_invitations }` |
| `team/member/seat/set` | Owner | `membership_id`, `workspace_id`, `seat` (`"editor"\|"reviewer"\|null`) | `{ membership_id, workspace_id, seat, member_revision, grant_revision }` |
| `team/member/remove` | Owner | `membership_id` | `{ membership_id, removed: true, member_revision }` |
| `team/workspace/files/list` | Member | `workspace_id`, `path?` | `{ workspace_id, seat, entries }` |
| `team/workspace/files/search` | Authenticated | `query`, `workspace_id?` | `{ matches }` (empty for unauthorized third account) |
| `team/workspace/file/read` | Member | `workspace_id`, `path` | `{ workspace_id, path, content }` |
| `team/workspace/file/write` | Owner/Editor | `workspace_id`, `path`, `content` | `{ workspace_id, path, bytes }` (re-checks grant at commit) |
| `team/workspace/preview/sign` | Member | `workspace_id`, `path` | `{ token, preview_url, download_url, expires_at }` |

- **`SessionOpened.seat`**: additive optional string (`"owner"` | `"editor"` | `"reviewer"`) set only on the opening connection's reply when opening a team workspace session; omitted on personal/solo sessions.
- **Scoped enforcement**: `session/open`, `session/history/search`, `turn/start`, `approval/respond`, `cron/*`, `/api/files*`, `/api/my/preview/sign`, `/api/preview-signed/*`, `/api/team/preview/{token}`, and `/api/team/download/{token}` enforce `(account, tenant, workspace, grant)` with `Referrer-Policy: no-referrer` on preview/download. Reviewer seats may list, search, read, preview, and download, while write, turn run, approval, and schedule actions return `-32003` (`data.kind = "team_seat_read_only"`).
- **Revocation notification (`team/grant/revoked`)**: on downgrade, grant removal, member removal, or account deletion, Core bumps the member revision, emits `team/grant/revoked` (`{ membership_id, workspace_id?, new_seat?, member_revision, grant_revision, reason }`), detaches live workspace event forwarders, interrupts active turns in the revoked workspace, evicts preview/download tokens, and re-checks live revisions at every serve and commit.

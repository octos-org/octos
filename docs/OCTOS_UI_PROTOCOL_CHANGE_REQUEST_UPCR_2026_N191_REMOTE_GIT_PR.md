# UPCR-2026-N191: Generic Remote Git Push, Pull Request, and CI Status (`session.remote_pr.v1`)

- **Status**: Proposed (PR 1: runtime engine + UPCR; PR 2: OUP RPC handlers + approvals)
- **Feature**: `session.remote_pr.v1`
- **Scope**: Kernel generic remote-repository capability for Code workspaces (`plan.md` §6 N191). Product UI (PR cards, CI badges, repair prompts) remains in `octoscode-web`.

## Methods

1. `session/remote/status` (read-only)
   - Request: `{ session_id, session_ref?, remote? ("origin"), branch?, forge? ("github"|"gitea"), api_base_url?, token_env? }`
   - Response: `{ status: "ok", remote, branch, head_sha, remote_url, forge, host, owner, repo, api_base_url, token_configured, token_source, can_write }`
   - `remote_url` strips any embedded userinfo. Tokens are never returned.

2. `session/remote/push` (mutating; requires write access + approval)
   - Request: `{ session_id, session_ref?, remote? ("origin"), branch?, force_with_lease? (false), set_upstream? (true), token_env? }`
   - Response: `{ status: "ok", remote, branch, head_sha, remote_url, approval: "rule_allow"|"approved" }`

3. `session/remote/pr/create` (mutating; requires write access + approval)
   - Request: `{ session_id, session_ref?, remote? ("origin"), head?, base?, title, body?, draft? (false), forge?, api_base_url?, token_env? }`
   - Response: `{ status: "ok", pr: { forge, number, url, title, state, draft, mergeable, head, base, head_sha }, approval: "rule_allow"|"approved" }`

4. `session/remote/pr/status` (read-only)
   - Request: `{ session_id, session_ref?, remote? ("origin"), pr_number?, branch?, forge?, api_base_url?, token_env? }`
   - Response: `{ status: "ok", pr: { ... } | null, checks: { state: "passing"|"failing"|"pending"|"none", total, passed, failed, pending, items: [{ name, status, conclusion, details_url }] } }`

## Security & Approval Rules

- **Read-only enforcement**: `session/remote/push` and `session/remote/pr/create` reject `PermissionProfile::ReadOnly` sessions (`read_only_session`), `WorkMode::Chat`, and team `reviewer` seats (`team_seat_read_only`).
- **Managed approval (N180)**: Write methods evaluate workspace `ResourceRule` policy (`Operation::Write` on `Selector::Domain`, plus `Operation::Execute` on `Selector::Command` for `git push`). Explicit `Deny` rejects; explicit managed `Allow` proceeds; otherwise the server emits `approval/requested` and waits for `approval/respond`.
- **Server-side credentials**: Requests never accept raw tokens. Tokens resolve server-side from profile keychain markers (`env_vars`) or configured env vars, inject into `git push` via an ephemeral `0o700`/`0o600` `GIT_ASKPASS` helper (never argv, env, or `.git/config`), and are scrubbed via exact match plus `octos_core::secret_redaction` before returning or logging.
- **SSRF protection**: Forge API calls disable HTTP redirects (`redirect::Policy::none()`), pin resolved DNS addresses, always block cloud metadata/link-local IPs (`169.254.0.0/16`, `fe80::/10`), and allow private/loopback self-hosted Gitea hosts only when explicitly allowlisted via `OCTOS_FORGE_ALLOWED_HOSTS`.

## IM Notification Delivery (`notifications.remote_pr.v1`)

- **Feature**: `notifications.remote_pr.v1` (advertised alongside `notification/{get,set,resolve}` in `client_hello` capabilities).
- **Session-only `EventKind` variants** (rejected on `Source::Cron`):
  - `remote_pushed` (`"Branch pushed"`): emitted when `session/remote/push` succeeds; deduplicated per `(remote, branch, head_sha)`.
  - `pull_request_created` (`"Pull request created"`): emitted when `session/remote/pr/create` succeeds; deduplicated per `(forge, owner, repo, pr_number)`.
  - `pull_request_checks_passed` (`"Pull request checks passed"`) / `pull_request_checks_failed` (`"Pull request checks failed"`): emitted when `session/remote/pr/status` observes a terminal check state (`"passing"` / `"failing"`) on an existing PR; deduplicated per `(forge, owner, repo, pr_number, head_sha, state)` so repeated polling never spams while a new fix commit emits again.
  - `approval_requested`: emitted by `session/remote/push` and `session/remote/pr/create` when interactive approval is required, carrying `approval_id`, `turn_id`, and `expires_at` so IM deep-link `notification/resolve` + `approval/respond` work out of turn.
- **Zero-leakage wire contract**: Outbound IM messages carry only the static `EventKind::summary()` and authenticated `?notification=<event_id>` deep link—never forge tokens, PR titles/bodies, diffs, or private repository URLs.

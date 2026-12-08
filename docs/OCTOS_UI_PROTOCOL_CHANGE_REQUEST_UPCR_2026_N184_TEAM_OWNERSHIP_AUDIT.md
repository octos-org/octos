# UPCR-2026-N184: Team Ownership Transfer & Durable Team Audit

- **Status:** Accepted (N184, third slice of `docs/team-workspaces.md`)
- **Depends on:** `UPCR-2026-N175` (`team.workspaces.v1`, `team.conditional-writes.v1`)
- **Scope:** Atomic team ownership transfer, last-owner protection, account-deletion isolation, and owner-scoped durable team audit with retention and operator export policy.

## 1. Capability Advertisement

When `team.workspaces.v1` is advertised on a verified named-account connection, the server also advertises:

- Features: `team.ownership-transfer.v1`, `team.audit.v1`
- Methods:
  - `team/owner/transfer/create`
  - `team/owner/transfer/get`
  - `team/owner/transfer/accept`
  - `team/owner/transfer/cancel`
  - `team/audit/list`

## 2. Ownership Transfer & Last-Owner Rules

- The last active owner cannot be removed (`team/member/remove` returns `team_cannot_remove_owner`) and cannot have their seat reassigned (`team/member/seat/set`).
- Only an active owner may call `team/owner/transfer/create` with `{ target_membership_id, owner_member_revision?, expires_in_secs? }` (TTL defaults to `86400`s, clamped `60..=604800`). At most one unexpired `pending` transfer may exist per tenant.
- `target_membership_id` must be an active non-owner member in the same tenant.
- `team/owner/transfer/get` returns `{ transfer: OwnershipTransfer | null }`. Details are visible only to `from_member_id` (role `"sender"`) and `to_member_id` (role `"recipient"`); all other callers receive `{ transfer: null }`.
- `team/owner/transfer/accept` (`{ transfer_id }`) executes inside a single SQLite `IMMEDIATE` transaction:
  1. Verifies transfer is `pending`, unexpired, `from_member_id` is still active owner, and caller's active `(tenant_id, user_id, account_created_ms)` matches `to_member_id`.
  2. Demotes `from_member_id` (`is_owner = 0`, increments `revision`) and upserts `editor` grants on existing team workspaces for `from_member_id` (upgrading any prior seat and bumping grant revision) so Core grants and the `ownership_transferred` (`new_seat: "editor"`) broadcast stay consistent.
  3. Promotes `to_member_id` (`is_owner = 1`, increments `revision`) and clears redundant per-workspace grants.
  4. Revokes open invitations issued by `from_member_id`, marks the transfer `accepted`, and appends the audit record in the same transaction.
  5. Broadcasts `team/grant/revoked` (`reason: "ownership_transferred"`) for `from_member_id` and evicts stale file tokens.
- `team/owner/transfer/cancel` (`{ transfer_id }`) may be called by `from_member_id` or `to_member_id`.
- Removing a member or deleting an account (`DELETE /api/admin/users/{id}`) revokes memberships, grants, open invitations, and cancels any pending ownership transfers involving that member. Recreating an account with the same `user_id` or `email` carries a new `account_created_ms` and restores nothing.

## 3. Team Audit Log

- Stored durably in `{data_dir}/team-workspaces/team.sqlite` (`team_audit_log`, `PRAGMA secure_delete=ON`), surviving server restarts.
- Schema fields: `id`, `timestamp` (RFC 3339), `actor_user_id`, `actor_member_id?`, `workspace_id?`, `action`, `target_id?`, `outcome` (`"allowed"` | `"denied"`), `reason_kind?`, `correlation_id`.
- **Content exclusion:** Never records bearer tokens, invitation secrets, prompt text, tool arguments, or file contents.
- **Transactional atomicity:** Every privilege mutation (`owner.set`, `workspace.create`, `invitation.create|accept|revoke|resend`, `member.seat.set`, `member.remove`, `account.delete.revoke`, `ownership.transfer.create|accept|cancel`) writes its audit record inside the same SQLite `IMMEDIATE` transaction; failure rolls back the mutation.
- **Data access & denials:** Records workspace file reads/writes, preview signing, preview/download serving, runs/approvals/schedules, and denied attempts (`team_seat_read_only`, `team_access_revoked`, `team_owner_required`, `team_wrong_account`, `team_revision_conflict`).
- **Owner-only tenant isolation:** `team/audit/list` (`{ actor?, action?, workspace_id?, outcome?, from?, to?, limit?, offset? }`) requires active owner authority (`team_owner_required` for non-owners and other tenants) and queries strictly `WHERE tenant_id = ?1`. Returns `{ entries, total, limit, offset, retention_days }`.

## 4. Retention & Operator Export Policy

- **Retention window:** Controlled by `OCTOS_TEAM_AUDIT_RETENTION_DAYS`, defaulting to **90 days** and clamped to **7..=3650 days**. Entries older than the cutoff are excluded from queries and purged inside SQLite (`PRAGMA secure_delete=ON`) on store open and audit reads.
- **Production enablement:** With this policy fixed, team audit is active whenever `OCTOS_TEAM_WORKSPACES=1`.
- **Operator export:** Team owners inspect only their own tenant via paginated `team/audit/list` (`limit` default `50`, max `200`). There is no public or cross-team export RPC; host compliance export is strictly an offline, host-privileged read-only NDJSON dump of `team_audit_log` columns (excluding all content and secrets).

## 5. Error Kinds

- `team_owner_required`, `team_wrong_account`, `team_revision_conflict`, `team_cannot_remove_owner`, `team_transfer_expired`, `team_transfer_cancelled`, `team_transfer_already_accepted`, `team_access_revoked`, `team_seat_read_only`.

# UPCR-2026-N185: Team Spend Attribution, Bounded Overrides & Route Compatibility

- **Status:** Accepted (N185, fourth slice of `docs/team-workspaces.md`)
- **Depends on:** `UPCR-2026-N175` (`team.workspaces.v1`), `UPCR-2026-N184` (`team.audit.v1`), `UPCR-2026-R196BC347` (`spend.limits.v1`)
- **Scope:** Per-member spend attribution in shared sessions, atomic cross-entry reservations and idempotent single settlement, bounded owner overrides (including unknown-price pause), and solo/legacy route isolation.

## 1. Capability Advertisement

When `team.workspaces.v1` is advertised on a verified named-account connection, the server also advertises:

- Feature: `team.spend.v1`
- Methods:
  - `team/spend/limits/get`
  - `team/spend/limits/set`
  - `team/spend/usage/get`
  - `team/spend/overrides/list`
  - `team/spend/override/respond`

Solo installs and deployments with `OCTOS_TEAM_WORKSPACES` disabled never advertise `team.spend.v1` or `team/spend/*`.

## 2. Attribution, Reservation & Settlement

- **Charged member:** Derived on the server from the authenticated initiator's active membership (`charged_member_id`) at admission for interactive OUP turns, verified IM bindings, and scheduled jobs (retaining `job_id`). Two editors sharing one session are reserved, settled, and reported separately.
- **Atomic multi-scope reservation:** Before any provider I/O on a team workspace, Core executes a single SQLite `IMMEDIATE` transaction in `{data_dir}/team-workspaces/team.sqlite` checking `charged + reserved + requested <= limit` across all applicable scopes (`team_day`, `member_day`, `member_session`, and `member_job` when `job_id` is set). Concurrent interactive, IM, and scheduled runs for the same member serialize on the same balances and cannot double-spend remaining allowance.
- **Idempotent settlement & restart recovery:** Each physical send carries a durable `attempt_id`. Settlement replaces its hold once with actual usage; replaying the same `(attempt_id, actual_microusd)` is an idempotent no-op, while a crash or restart before settlement preserves `reserved_microusd`.
- **Usage visibility (`team/spend/usage/get`):** Team owners inspect team totals, per-member breakdowns, historical `unattributed` rows (`charged_member_id IS NULL`), and `unknown_runs` (unpriced calls separated from known `cost_microusd`). Editors and reviewers inspect only their own totals.

## 3. Limits & Bounded Overrides

- `team/spend/limits/get` returns policies (`team`, `member:<id>`, `job:<id>`) and live UTC-day balances (`charged_microusd`, `reserved_microusd`, `unknown_count`). Non-owners see only their own member policy and balance.
- `team/spend/limits/set` requires active team-owner authority and `expected_revision` (returning `team_revision_conflict` on mismatch) and commits the limit change together with a durable `team_audit_log` row (`spend.limits.set`) in the same `IMMEDIATE` transaction.
- When a cap is hit (`limit_exceeded`) or a capped call lacks configured pricing (`unknown_price`), Core pauses before spending and persists a `team_spend_overrides` record (reused by retries and unattended triggers) showing `charged_member_id`, `affected_limits`, remaining allowance, and `estimated_max_microusd` (`null` when unpriced).
- `team/spend/override/respond` (`{ override_id, decision: "approve" | "deny", approved_max_microusd? }`) re-verifies live team-owner authority inside the `IMMEDIATE` transaction and writes an atomic audit row (`spend.override.approve` / `spend.override.deny`). Approving requires an explicit `approved_max_microusd >= estimated_max_microusd` and fails closed with `team_spend_bound_unenforceable` when the call is unpriced (`unknown_price`), keeping it paused until a priced model or tariff is configured. Consumption re-checks owner authority and policy revision and marks the override `consumed` so it cannot be reused.

## 4. Compatibility & Legacy Route Isolation

- Solo upgrades keep existing personal profiles, sessions, and private history intact without creating `team-workspaces/`.
- Disabling `OCTOS_TEAM_WORKSPACES` after team data exists preserves `team.sqlite`, managed roots, and audit/usage history on disk while failing closed (`team_disabled`) across all OUP commands, raw AppUI RPCs, `session/history/list`, `workspace/*`, catalog bootstrap, HTTP file/preview routes, and scheduled jobs targeting `team-workspaces/`.
- Legacy clients and personal routes cannot list, open, read, write, preview, download, or search shared team content.

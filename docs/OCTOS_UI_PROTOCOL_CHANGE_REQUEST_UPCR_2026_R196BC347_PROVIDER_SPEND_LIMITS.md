# UPCR-2026-R196BC347 — Hard spend limits on model calls

Status: proposed for protocol review

## Decision

Let a profile owner cap model spend across a UTC day, within each session, and
for an individual scheduled job. Core checks the next potentially billable
request before sending it. When the remaining budget cannot cover it, Core
pauses the turn and asks the owner to authorize the cost of continuing. This
works with the browser closed, including for IM messages and scheduled turns.

## Existing accounting and admission

| Current path | What it establishes |
| --- | --- |
| [Profile configuration](../crates/octos-cli/src/profiles.rs) and [CostBudgetPolicy](../crates/octos-agent/src/cost_ledger.rs) | Profile `cost_budget` inherits defaults and describes per-dispatch, per-contract and global swarm ceilings. The optional accountant used by [spawn](../crates/octos-agent/src/tools/spawn.rs) and [swarm dispatch](../crates/octos-swarm/src/dispatcher.rs) writes attribution to redb. Its reservations live in process memory, and a historical read error can be treated as zero. Keep these existing limits independent and enforce both where they apply. |
| [PersistentUsageLedger](../crates/octos-store/src/usage_ledger.rs), [OUP](../crates/octos-cli/src/api/ui_protocol_transport.rs) and [gateway SessionActor](../crates/octos-cli/src/session_actor.rs) | Completed-run usage has profile, session, run, UTC timestamp, tokens and optional USD. Analytics distinguish unavailable prices. A run can contain several attempts. A completed-run row is too late to authorize any of them. |
| [Provider calls](../crates/octos-llm/src/provider.rs), [retries](../crates/octos-llm/src/retry.rs) and [failover](../crates/octos-llm/src/failover.rs) | Both streaming and non-streaming calls can incur charges. One logical call can reach several physical sends or different models. The enforcing boundary must see the selected route and the final billable request. |
| [Cron delivery](../crates/octos-cli/src/runtime/profile.rs) and [occurrence semantics](OCTOS_UI_PROTOCOL_CHANGE_REQUEST_UPCR_2026_059_SERVE_CRON_DELIVERY.md) | Serve passes the originating profile, session, job ID and scheduled time to the continuation queue. That durable identity can survive retries and a one-shot job's deletion. Carry it through provider admission on both serve and gateway. |

## Server policy and discovery

Propose the OUP feature `spend.limits.v1` and methods `spend/limits/get` and
`spend/limits/set`. Advertise the feature only once **all** covered entry
points sharing the profile use the same enforcing ledger. Advertise each
method only to callers authorized for it. Missing capability leaves existing
servers and browser-local reminders usable. Only a successful Core response
can confirm a saved policy, a hold, or the outcome of a spend decision.

- A profile target sets two independently nullable ceilings. `daily_microusd`
  covers every session of that profile. `per_session_microusd` applies
  separately to the lifetime of each canonical session in that profile.
  A job target sets `job_microusd` for the lifetime of one server-issued job
  ID across occurrences. Renaming a job preserves its balance. One attempt
  debits every applicable axis once. Job and session totals overlap daily
  totals and must never be added together to measure profile spend.
- All amounts are integer millionths of USD, from zero through the JSON
  safe-integer maximum. Zero permits only provably free calls without a grant.
  Null disables that axis. Resolve the authenticated profile and job or
  session ownership on the server. Only the owner or an authorized administrator
  may change limits or authorize additional spend. Ordinary session ingress,
  agents and jobs cannot grant themselves that authority.
- Get takes a target of `{"kind":"profile"}` or `{"kind":"job","job_id":"j1"}`.
  An authorized profile read may include a `session_ref` to request that
  session's balance. Set replaces all limits of its target and requires the
  revision from get. Reject omitted fields, stale revisions and invalid values
  without changing the policy. Both return the persisted target, revision,
  limits, accounting start time and balances for the selected scopes. Each
  balance exposes charged and reserved amounts, and the daily balance carries
  its UTC date. Reads and writes on a different owner's target disclose no balance.

A profile update after reading revision 7 and the resulting server receipt follow.

```json
{"target":{"kind":"profile"},"expected_revision":7,"limits":{"daily_microusd":5000000,"per_session_microusd":1000000}}
```

```json
{"target":{"kind":"profile"},"revision":8,"limits":{"daily_microusd":5000000,"per_session_microusd":1000000},"accounting_started_at":"2026-12-01T08:00:00Z","balances":{"daily":{"utc_date":"2026-12-01","charged_microusd":400000,"reserved_microusd":60000}}}
```

A session read adds a `session` balance. A job read returns a `job` balance.
Both use the same charged and reserved fields. An affected balance also carries
`cost_unknown: true` while unbounded spend prevents admission. Before first
activation the start time is null and there are no enforcement balances.

## Admission, settlement and recovery

1. Bind the profile, canonical session and any originating job to the turn
   on the server. Enforce on OUP interactive and queued turns, gateway/IM and
   scheduled turns, including continuations, delegated workers, model-using
   tools, compaction and retries on their behalf. Child work retains the
   initiating budget identity. A backend without enforceable cost bounds must
   stay paused while a relevant limit is active. This contract covers model
   calls attributable to the turn. Independently billed external services
   such as a user's purchases through a tool are outside its scope.
2. Before each physical send, compute a conservative upper bound at the
   selected provider's applicable rates, rounding charges up to microdollars.
   Include the complete input, maximum billed output, cache premiums and any
   other billable components. Enforce the output bound on that request. A
   heuristic token count, missing tariff or missing output bound cannot prove
   affordability. A route must enforce the bound on **all billed output**,
   including reasoning tokens and any server-side tool loop. An optional,
   silently ignored or visible-output-only token limit does not qualify.
   With an active cap, pause an unpriceable request and expose
   the missing bound. It can proceed after a bounded route or tariff becomes
   available and admission succeeds. With every applicable cap unset, unknown
   pricing retains the existing execution and unknown-cost reporting behavior.
3. In one durable transaction across applicable axes, admit only if
   `charged + reserved + requested <= limit` on each active axis, or consume
   an applicable one-attempt grant as described below. Commit the reservation
   before I/O. Separate workers, processes and transports must serialize against
   the same balances. An unavailable ledger under an active cap pauses dispatch.
   The UTC day is the date of reservation on the server clock. A send crossing
   midnight settles to its original day. The next attempt uses the new day.
   Session and job balances continue. Tightening limits respects existing holds
   and applies to subsequent admissions.
4. Key each attempt by durable server identity. On settlement, replace its
   hold once with actual priced usage and release the remainder. An unsent
   cancellation or confirmed unbilled response releases the hold. A timeout,
   disconnect, interrupted stream, missing final usage, lost receipt or crash
   after a possible send retains the full hold until definitive reconciliation. A new physical retry
   or fallback needs its own reservation. Replaying a receipt or reconnecting
   never sends again or charges twice. Recover holds and pending approvals
   before admitting new work. A storage error cannot turn unknown spend into zero.
5. Report the first activation time. Drain or account for already in-flight
   calls before confirming activation. Enforcement covers spend from that
   boundary. Historical usage remains available through analytics. Editing,
   disabling and re-enabling a ceiling preserves balances and outstanding
   holds. If an intervening uncapped call has unknown cost in a newly capped
   scope, report that uncertainty and pause further paid calls in that scope
   until its amount is bounded or the period ends.

## Paused turns and one-attempt consent

At a limit, atomically checkpoint the pending attempt and create one durable
approval before any provider send. Keep the turn active at this boundary.
Emit `approval/requested`, return the same ID in the `pending_approvals`
section of `session/hydrate`, and accept decisions via `approval/respond`. Add `approval_kind: "spend"` and matching
`typed_details.spend` with the blocked scopes, balances, limits, proposed
route, maximum attempt cost and maximum extra spend required per scope. The
fallback title and body must communicate that continuing can cost money and
state the maximum authorized amount. Future IM delivery can relay the same
approval ID. A disconnected client or an unattended turn can wait without
failing or consuming money. A paused cron occurrence stays delivered and
resumes at its pending attempt without firing the job again.

For each scope, the extra spend shown is the portion of the attempt bound
that exceeds the remaining headroom (zero remaining when already over budget).
Approval grants at most that extra spend for this attempt on each named scope.
Policy stays in force. Atomically recheck rates, route, policy, balances and
authority before consuming the grant. If the decision is stale or the
displayed terms cannot cover the send, require fresh consent. Charge the full
cost to all matching scopes, including authorized excess. Reject broader
approval scopes and automatic approval policies for spend. Denial or turn
cancellation ends the pending work without sending. Repeated decisions, late
replies and recovery must never consume a grant twice. A missing price or
unavailable ledger cannot be overridden by a generic approval.

## Acceptance after protocol review

Use a controlled provider with a request counter, a controllable UTC clock
and a durable store. Observe provider sends as well as client receipts.

- With a daily limit of 100 units, race two sessions requesting 60 each. One
  sends and one pauses. Settle the first for 40, then admit the second for
  exactly the remaining 60 after resuming the pending attempt. Repeat across
  foreground and IM entry points.
- Carry a pre-midnight hold across restart and settle it after midnight.
  Verify a fresh daily balance and unchanged lifetime session/job balances.
  Run two jobs targeting one session and repeat one occurrence. Check separate
  job totals, shared profile spend and a single decision per paused attempt.
- Reach a limit with the owner offline. Reconnect and recover the same
  approval. Exercise denial, one bounded approval, a duplicate response, a
  changed route, an interrupted stream and a retry. Reconcile held funds and
  count physical sends through restart.
- Use a route that accepts a token limit but has no enforceable upper bound
  for billed reasoning or server-side tool use. With a cap, Core pauses and the provider receives zero requests. A bounded route
  may resume only after a new quote passes admission.
- Deny a pending attempt and count zero sends, including automatic compaction
  and retries on its behalf. A separately initiated continuation needs fresh
  admission for every physical send. Neither a denial nor a consumed grant
  can authorize a later retry, fallback or compaction request.
- With no cap, existing known- and unknown-price turns still execute. With a
  cap, unknown prices and ledger failures produce zero sends. Exercise a
  stale policy update, unauthorized spend consent and a client on an older
  Core. The client displays the last confirmed server outcome.

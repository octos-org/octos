# ADR & UPCR index

Fact-only index of the architecture decision and protocol change records in
this repository. Statuses below are copied from each document's own header
and only edited when merge or current-code evidence supports the correction;
records the owner has not ratified stay **Proposed**. This index is not a
gate — no lint enforces it (deliberate, per the no-other-lint-gates rule).

## docs/adr/ — ADRs

| Document | Status (as stated) | Evidence / relations |
|---|---|---|
| [automatic-workspace-peer-teams](automatic-workspace-peer-teams.md) | Accepted | Implemented in backend and TUI source; not yet released |
| [m12-phase-d-auxiliary-rest-to-ws](m12-phase-d-auxiliary-rest-to-ws.md) | Accepted | Implementation landed across #912 (server frames) and follow-ups |
| [mcp-rmcp-oauth-migration](mcp-rmcp-oauth-migration.md) | Implemented | All four increments landed (branch `feat/mcp-rmcp-oauth`) |
| [oasp-protocol-support](oasp-protocol-support.md) | Accepted | Phases 1–4 landed across #4196–#4199; live `OminiX-API` E2E and upstream `oasp-sdk-rs` v0.2 remain |
| [octos-diagnostics-extraction-scope](octos-diagnostics-extraction-scope.md) | Scope record | Defines the shared `octos-diagnostics` crate boundary (octoscode#182 "Sharing") |
| [oup-backend-validation-2026-09-14](oup-backend-validation-2026-09-14.md) | Validation record | Dated OUP/backend integration validation snapshot |
| [oup-semantic-boundary-context-cache](oup-semantic-boundary-context-cache.md) | Implemented | OUP/OctosCode and chat paths implemented; soak limits noted in the record |
| [peer-collaboration-parity](peer-collaboration-parity.md) | Proposed | Nothing implemented yet — references FLEET-RUNTIME-ADR |
| [personal-memory-tiers](personal-memory-tiers.md) | Accepted | Implemented through phase 3 per the record |

## docs/ — milestone ADRs

| Document | Status (as stated) | Evidence / relations |
|---|---|---|
| [M9-LEDGER-DURABILITY-ADR](../M9-LEDGER-DURABILITY-ADR.md) | Accepted | Ledger durability design; M9-FIX-05 gaps are documented inside |
| [M9-ALPHA-SOLE-TRANSPORT-ADR](../M9-ALPHA-SOLE-TRANSPORT-ADR.md) | **Proposed** | Addendum to the M9 milestone; awaiting owner decision |
| [M9-GAMMA-SERVER-PROJECTION-ADR](../M9-GAMMA-SERVER-PROJECTION-ADR.md) | **Proposed** | Depends on M9-α; awaiting owner decision |
| [FLEET-RUNTIME-ADR](../FLEET-RUNTIME-ADR.md) | **Proposed** | Final Accepted/Superseded pending owner decision; a dated current-facts note (octos-swarm retired #3738, fleet wired via `agent_orchestrator/fleet_bridge.rs`) is attached to the header |
| [FLEET-KERNEL-FOUNDATION-SPEC](../FLEET-KERNEL-FOUNDATION-SPEC.md) | Draft | Grounded design the fleet ADR drives |

## UPCR — UI Protocol change records

- Template: [../OCTOS_UI_PROTOCOL_CHANGE_REQUEST_TEMPLATE.md](../OCTOS_UI_PROTOCOL_CHANGE_REQUEST_TEMPLATE.md)
  (includes the amendment & changelog convention).
- Current records live next to it in `docs/`; ids are decentralized
  (the `R` + 8 hex digits convention in the template) and the frozen
  numbered-era registry below receives no new rows. (The mint/lint scripts
  the template cites were removed from the tree by #3556 — noted here so
  the index never points at files that do not exist.)
- [upcr/README.md](../upcr/README.md) is the frozen registry of the
  numbered era (`UPCR-YYYY-NNN`) and receives no new rows.

## Reading notes

- "Zero Superseded" is not a defect: decisions are retired by amendment
  records, not by editing history.
- Corrections here must cite merge or code evidence; owner-only calls
  (status ratification, ADR lifecycle policy) are marked as pending rather
  than decided by this index.

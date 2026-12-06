# Core / octoscode / octoscode-web compatibility record

Status: **record + proposal for owner decision** — this document describes
today's negotiation surfaces and what a machine-readable manifest could add.
It is **not** an approved API contract; owners decide whether the current
negotiation is sufficient before any machine field is adopted (#3497).

Scope is deliberately limited to **Core (octos), octoscode and
octoscode-web**. The embedded octos-web SPA previously served at `/app/` is
deprecated and removed (#3575/#3599); nothing here re-adds pair/version
metadata for it, restores the deleted Core fixture caller (T-0929 keeps the
OUP fixture replay on the Web side), or introduces a paired release gate.

## What exists today

### 1. OUP protocol / schema / feature negotiation

The wire contract is `octos-ui/v1alpha1`
(`crates/octos-ui-protocol/src/ui_protocol.rs`,
`UI_PROTOCOL_V1`) with `UI_PROTOCOL_SCHEMA_VERSION = 1`, specified in
[OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24](../api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md).

- **Capabilities payload**: `UiProtocolCapabilities` carries
  `version`, `capabilities_schema_version`, `supported_methods`,
  `supported_notifications`, `supported_features` and per-item
  `unsupported` reports (`UnsupportedCapabilityReport`).
- **First-slice baseline**: `UiProtocolCapabilities::first_server_slice()`
  is the no-header compatibility baseline returned to clients that never
  asked for features. Features that would alter byte-level legacy responses
  (e.g. projection envelope v2, `context.semantic_cache.v1`,
  `context.state.v1`, `turn.steer.active_only.v1`) are deliberately filtered
  out of this slice and only claimed after explicit negotiation
  (`for_negotiated_features`, UPCR-2026-007).
- **Change control**: any protocol change goes through a UPCR document and
  the check-ui-protocol-upcr CI gate; feature additions are additive and
  gated by negotiation, never by version matching.

### 2. Repository pins

- **octoscode-web** lives at
  [octos-org/octoscode-web](https://github.com/octos-org/octoscode-web).
  [UPGRADE-v2.1.0](UPGRADE-v2.1.0.md) instructs operators to match the web
  client to the runtime's companion release; the web repo's getting-started
  guide lists the compatible runtime versions. The pin today is
  **documentary**: each release notes the companion client, no machine
  enforcement exists.
- **octoscode** (app host) pins the octos crates by revision and is
  responsible for keeping its pinned revision aligned with the runtime it
  talks to (AGENTS.md: pin related Octos crates together in consumers).

### 3. `/api/version`

`GET /api/version` (public, no auth) returns
`{service, version, build_date, tunnel_domain}` where `version` is
`CARGO_PKG_VERSION(+git_hash)`. Its role today is **advisory**: operators and
debugging flows read it, but no client handshake consumes it, and it is not
part of OUP negotiation.

### 4. octoscode-web status

octoscode-web currently **requires a v2.1.0-series runtime** and is itself
**not yet released** — its compatibility list is guidance for operators
tracking main, not a published compatibility matrix.

## What a machine-readable manifest could add (proposal)

If the owner decides the current negotiation is insufficient, a manifest
(checked into Core, e.g. `api/client-compatibility.json`) could encode:

1. `runtime.min_version` / `runtime.recommended` per client repo
   (octoscode, octoscode-web), sourced from the existing release notes
   instead of duplicated prose.
2. `features.required` — the minimum `supported_features` a client needs
   (today only discoverable by reading `UiProtocolCapabilities` docs).
3. `endpoints.versioned` — whether `/api/version` gains a stability
   promise for machine consumers.

Open questions for the owner: does the existing negotiation plus release
notes already cover upgrade decisions? Should the manifest be normative
(enforced in CI) or advisory? Is any paired release gate wanted (this
document takes no position; none is proposed)?

## Explicit non-goals

- No pair/version metadata for the removed embedded octos-web.
- No restoration of the deleted Core fixture caller.
- No paired release gate between Core and octoscode-web.
- No change to any negotiation code path — this is documentation only.

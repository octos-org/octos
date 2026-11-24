# UPCR-2026-R4BEA012D — Workflow consumption of peer results

Status: proposed

A workflow can stage an ordinary peer directly with the existing
`peer/prepare` method. An open owner supplies `workflow_run` and declares
`inputs` under its existing read scope. Each created peer retains its owner,
brief, input delivery evidence and numbered result. The new feature
`peer.workflow_dispatch.v1` lets clients check support before sending work.

The run identifier is recorded before the brief becomes visible. A workflow
consumes the results of its own peers. The live and restart paths use the same
membership rule for conversational master synthesis. Ordinary peers in a mixed
fleet retain their own notification and synthesis behavior.

The workflow client persists its plan and dispatch intent, verifies the
returned run identifier, opens each staged session and starts the turn.
It correlates results to page, stage and candidate before advancing.

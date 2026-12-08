# Check, review and collaboration

Tools measure; they do not prove the model understood an image. Use the task's
selected vision model. Maker edits, Reviewer judges, Supervisor routes work
using the original evidence.

## One check per cycle

```json
{"action":"check","cycle":"attempt-b/cycle.json","output":"attempt-b/check.json"}
```

`check` returns every open native finding of the cycle in one response:
`status`, `failed`, `unknown`, `by_code`, `diagnosis` and up to 40 `findings`
(`omitted_findings` counts the rest; the full report goes to `output`). Model
claims cannot clear a measured failure. Unknowns are missing measurement, not
confirmed defects.

Add `"record":true` once the content and layout are settled. Later checks keep
those constraints, so moving or deleting a recorded target reports
`CONSTRAINT_CHANGED` instead of clearing a failure.

## Look at the pixels once

Put the overview and every suspect region of all pages into one `review_sheet`
call (normalized `0..1` boxes, `.jpg` output). Inspect ownership, containment,
alignment, direction and typography against the original, the blank and the
actual render, including neighbors. Changed pixels only show that something
changed; judge the result, not the diff.

`review_pack`, `review_view`, `review_submit`, `review_merge`,
`evidence_record` and `evidence_retarget` are retired. They return
`status:"retired"` without evaluating anything; use `check` and `review_sheet`.

## Local repair

Build repairs into fresh cycle directories; preserve original images and the
last accepted output. Inspect changed areas and neighbors, and record candidates
before replacing deliveries. No automatic artwork rewriting occurs.

Preserve an unresolved dispute as unresolved. Do not reset policy or add a role
after failures to clear it. Use the existing stagnant_attempts and user/host
budget: stop a stagnant repair method and return candidate plus remaining
defects, never declare full quality acceptance. Repeated same-model votes are not
independent pixel evidence. Do not create another supervisor loop.

## Use the host's actual collaboration tools

On Octos a staged peer uses `peer_publish` for an intermediate checkpoint with
exact artifact paths and readiness; it is not a final result or an instruction
to another peer. Supervisor uses `peer_gather` to read it, then `peer_send_input`
to route a review or repair to the same peer. Peers do not have master-only
`peer_send_input`, and subagent `send_input` is not an alternative peer channel.

`peer_gather(wait_ms:60000)` waits for a blackboard change or timeout, and is
cancellable. Timeout is not completion; compare task/turn and artifact versions.
Only the final returned result is marked consumed, not intermediate polling.
Publication alone does not start a new peer turn — dispatch follow-up work via
`peer_send_input` (which wakes an idle peer into its next turn). Do not resend
the same assignment while its peer is still working.

For reconstructions with registered source lines, keep the returned source IDs
on editable objects and repair by the same IDs. If review discovers a new line,
register it with `source_lines` and check a new cycle containing it.

# Check, review and repair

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

## Repair

Fix every listed problem and every visual defect in one `patch` + `cycle` into
a fresh directory, then `check` again. Preserve original images and the last
accepted output. Stop a stagnant repair method within the user/host budget and
return the candidate plus remaining defects; never declare full quality
acceptance. Repeated same-model votes are not independent pixel evidence.

## Collaboration on Octos

A staged peer uses `peer_publish` for an intermediate checkpoint with exact
artifact paths; Supervisor reads it with `peer_gather` and routes review or
repair to the same peer with `peer_send_input`. Publication alone does not start
a new peer turn. Do not resend an assignment while its peer is still working.

For reconstructions with registered source lines, keep the returned source IDs
on editable objects and repair by the same IDs. If review discovers a new line,
register it with `source_lines` and check a new cycle containing it.

# Review pack, submit, and collaboration

These operations preserve observations; they do not prove the model understood
an image. Use the task's selected vision model. Maker edits, Reviewer judges,
Supervisor routes work using the original evidence.

## Review a cycle

```json
{"action":"review_pack","cycle":"attempt-b/cycle.json","output":"review/b",
 "previous_cycle":"attempt-a/cycle.json"}
```

Read `view_index` and author the returned `observations_template`, preserving its
`review_id`. Review every object in `objects_requiring_review` together with the
all-page overview/sweep views and every changed region with its neighbors.

Reviewer reads original/blank/current crops and complete object boundaries,
including neighboring labels. Surface/OCR candidates can identify shadows,
glows, or the wrong side of a ribbon; they do not establish semantic ownership.
Use `view-index.json` measurements as questions to check against all three images.

Relation responses use `defect`, `intentional` or `unknown` with a concrete
`basis`. `intentional` requires a measured `support_id`; keep actual defects or
uncertainty as `defect`/`unknown`.

A positive artwork-contact count samples nontransparent glyph pixels, not spaces
between letters. Inspect the reported sample points on the actual glyphs. The
2-render-pixel contrast probe can reflect benign proximity or texture, so it
does not alone prove occlusion; explain that distinction using original, blank
and current pixels. Do not dismiss glyph samples as whitespace.

For pages with complete bound whole-page comparison observations, review_submit
also fills missing inspected-page coverage arrays. It carries observed coverage,
not a pass verdict. Incomplete comparisons and object checks remain blocking.

Build repairs into fresh cycle directories; preserve original images and the
last accepted output. Inspect changed areas and neighbors before replacing
deliveries. Stop a stagnant repair method within the user/host budget and return
the candidate plus remaining defects; never declare full quality acceptance.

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

For reconstructions with a registered source line inventory, the review draft includes `source_line_reviews` for the current candidate, including lines with no native object. Use the original region indicated by `source.box` or `source.polygon`, its coordinate canvas, the current render and the linked text. Submit each observed `page`, `source_line_id`, `status` and a specific `observation`. Use `native` for verified editable text, `defect` for a visible discrepancy, `unknown` for unresolved evidence, `not_text` for a detected non-text mark, and `illegible_artwork` for an unreadable marking visibly preserved as artwork. If review discovers a new line, register it and review a new cycle containing it.

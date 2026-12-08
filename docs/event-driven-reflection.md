# Progress feedback without periodic model calls

The conversation loop does
not run a separate reflection after a number of calls, accumulated tokens,
elapsed time, or edits to one file. These counters measure work; they do not
prove that work has stalled.

The result-aware detector appends a warning to the actual tool result when a
one-, two- or three-step pattern of tool names, arguments and returned text
repeats three times. Unchanged peer reads
receive the asynchronous-polling warning: the peer may still progress, so use
other work or a bounded wait and gather the actual result. A changed result
breaks the identical-result streak. This feedback is available to the next
ordinary model request, with its normal tools and configuration. It does not
add a tools-disabled request, replace the tool result, fabricate a final answer,
or claim that a successful command proves task quality.

## Scope

No new model, API, tool schema or presentation-specific detector is introduced
in the runtime. Tool-declared `do_not_retry_same_turn` restrictions, provider
error recovery, approval handling, budget limits, context compaction, optional
verifier and final-answer checks retain their own paths.
Inline warnings remain part of real tool results; no new persistence or
rewind format is added.

### Execution and limits

There are no pre-execution signature heuristics: neither a
third identical request nor an alternating request pattern stops execution
before observing results. This applies to arbitrary tools, not a list of known
polling tool names. The generic hint no longer predicts that a future result
must be identical or instructs the agent to declare completion.

Repeated results alone do not force termination. Configured
iteration/token/time budgets still stop bounded tasks; the regression suite
checks an indefinitely repeating provider against an explicit iteration budget.
With no configured cap, a model can ignore hints and keep working. This change
does not claim to solve semantic convergence. Timestamp differences, different
arguments and media changes not represented in returned text remain limitations
of text-result fingerprints.

This is deliberately a small change on top of the tested tool-I/O candidate.
It does not import other experimental branches or change deployed runtime pins.

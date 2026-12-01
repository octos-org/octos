# UPCR-2026-RD8B7C057 — Terminate a conversation turn after repeated tool failures

Status: proposed

The repeated-failure budget applies to user-driven Chat and Code turns. Spawned workers and autonomous continuations keep their existing retry budgets. The two N22 observations involved repeated failed file deliveries interleaved with successful diagnostic commands, and a 300-second foreground command proposed after several unsuccessful attempts.

## Runtime behavior

Count unsuccessful tool rounds within one user turn using the dispatcher's success bits. A round containing any success resets the general counter. Its limit comes from the existing tool-execution retry budget (default five). Three failed rounds involving file delivery stop the turn even with unrelated diagnostics in between. Successful delivery resets this counter.

When three of the last twelve foreground exec_command rounds failed, a request for another foreground command with a timeout exceeding the configured interactive budget (default 120 seconds) ends the turn before starting that command. The retry sequence also ends once those recent failures span the configured interactive timeout. Five failed foreground command rounds in the same window use the existing tool-execution limit even when failures are fast. A successful workspace edit or patch resets the foreground command window so the user can iterate on failing tests. Read-only probes leave the window intact. A follow-up starts with fresh counters. Ordinary long commands keep their requested timeout, and commands that explicitly yield a session retain their normal semantics.

## Protocol and compatibility

The existing errored turn terminal carries turn_failed and a bounded excerpt from the last tool error. The partial response retains the executed assistant/tool pairs, file changes, accepted deliveries and usage. No extra provider call is needed to summarize failure. The next message can use the completed work; the user chooses whether to continue with a different file or format. Existing permission checks, grants, RPC methods and wire shapes apply.

## Verification

Exercise renamed delivery attempts separated by successful reads, an expensive foreground retry after command failures, a command with its own short timeout and a fresh follow-up. Check the OUP terminal and composer, the retained file, and the normal long-timeout path. Compare real XLSX and PDF office requests in isolated sessions.

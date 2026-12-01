# UPCR-2026-R149B0960 — Ground Chat delivery summaries in the finished document

Status: proposed

## Decision record

A Chat summarizing a structured deliverable should read the finished file or use a reproducible calculation on the records it delivered. When neither is possible, it should point to the file and omit unverified figures. A successful Chat attachment receipt reminds the model to read a finished text table before quoting its figures. Calculated asides need the same checks as the main comparison. A brief should attribute reported facts to their sources and label interpretations of scope, cause or ownership as uncertain wherever the sources leave them open.

When the user requests a document to forward without specifying a format, the Chat can offer a Word document if it has write access and both the native Office writer and attachment tool are reachable on the turn. Otherwise it asks which format the recipients can open before creating an alternative. An explicit format takes precedence.

The implementation uses the existing session permissions, final Chat tool registry and system prompt. It introduces no RPC methods or persisted fields. The guidance is model-facing and the content of an individual response still requires verification.

# UPCR-2026-RC31B5B37 — Report exhausted provider rate limits on text turns

Status: proposed

## Decision record

When a configured provider exhausts its retry budget on HTTP 429, text turns report the existing `rate_limited` terminal error code. This applies both to a turn with saved partial progress and to a failure before any output. The original error detail and accumulated usage remain available. A client can display the reason and let the operator start a new turn when capacity returns. No new RPC or fields are required.

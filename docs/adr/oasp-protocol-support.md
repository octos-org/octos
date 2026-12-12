# Full OASP/1.0-draft protocol support in Octos

- **Date:** 2026-12-11 | **Status:** Accepted (Phases 1–4 implemented)
- **Baseline audited:** `origin/main` (`6496915a6`), `oasp-sdk` `v0.1.1` (`OminiX-ai/oasp-sdk-rs`), `OASP-SPEC-1.0-DRAFT` (2026-12-03)
- **Implementation PRs:** #4196 (`a849e4ada`), #4197 (`ab9e7ad70`), #4198 (`a798b7820`), #4199 (`2c9031796`)
- **Scope:** `octos-core`, `octos-llm`, `octos-agent`, `octos-ext-peers`, `octos-ext-voice`, `octos-services`, `octos-cli`, upstream `oasp-sdk-rs`
- **Related records:** [OUP semantic boundary context cache](oup-semantic-boundary-context-cache.md), [Always-on agent runtime](always-on-agent-runtime.md), [Peer collaboration parity](peer-collaboration-parity.md)

## Decision

Expand Octos's Open Agentic Session Protocol (`oasp/1.0-draft`) integration beyond its initial single-turn `LlmProvider` adapter to cover full **L0 Core (`oasp.core.v1`)** and **L1 Scheduling & Groups (`oasp.sched.v1`, `oasp.group.v1`)**, plus selective **L2 (`oasp.cluster.v1`, `oasp.multimodal.v1`)** adoption:

1. **L0 leak-free lifecycle:** send `task.cancel` when an active OASP `ChatStream` drops; generate per-attempt `idempotency_key` and recover transient disconnects via `task.attach(task_id, after_seq)`; wire `response_format` → `output_constraint`, `seed`, `ensure_ready()` UDS context-window discovery, `-32021`/`-32022` error mapping, timing/KV-tier telemetry, and `rustls-tls-webpki-roots` for `wss://`.
2. **L1 scheduling & context lifecycle without leaking OASP into `octos-kernel`:** add optional provider-neutral `schedule: Option<CallSchedule>` on `ChatConfig` (ignored by non-OASP providers so cloud wire caches remain byte-identical) and an optional `LlmProvider::oasp_session()` accessor (delegated through transparent wrappers) for `ctx.hint`, `ctx.pin`/`ctx.unpin`, `ctx.drop(cascade: true)`, and `task.reprioritize`.
3. **L1 correlated task groups (`group.*`) & shared `ctx.fork`:** support `all` (fixed `expected_members` or dynamic `group.seal`, `shared_ctx_id`, `straggler_boost`), `race`, and `quorum(k)` (`cancel_on_fail`) with task-local `group_id`/`ctx_id` propagation and `-32014` (`GroupClosed`) handling.
4. **Closed-loop telemetry & multimodal:** opt-in `engine/state` + `kv/residency` push and `OaspHttpClient` snapshots for routing/diagnostics; OASP `Modality::Embed`/`Asr`/`Tts` with HTTP fallback; track upstream `oasp-sdk-rs` v0.2 for L2 `task.pause`/`task.resume`, `ws_binary`, and remaining spec error codes.
5. **Crate boundaries:** keep `crates/octos-kernel` OASP-free and `octos-llm/oasp` optional so `--no-default-features` and `octos-minimal` stay unaffected.

## Baseline gap audit (`origin/main` @ `6496915a6`)

OASP defines 19 JSON-RPC 2.0 methods and 5 notification streams (`task/event`, `group/event`, `engine/state`, `kv/residency`, `ctx.hint`); `oasp-sdk-rs v0.1.1` implements 16 methods. At baseline, `OaspProvider` (`crates/octos-llm/src/oasp.rs`) invoked only **3** (`oasp/hello`, `task.submit`, and fire-and-forget `ctx.hint(ToolWait)`), and helpers `with_schedule()` / `hint_tool_wait()` had zero callers.

| Area | OASP/1.0-draft & `oasp-sdk-rs v0.1.1` | Baseline (`6496915a6`) | Gap |
| --- | --- | --- | --- |
| **Transports & Auth** | WS (`/v1/oasp/ws`, Bearer, `x-ominix-principal`, `x-ominix-max-priority`), UDS (`unix://`), multiplexed | WS + UDS + reconnect; no `with_principal`/`Acl`; `rustls-tls-native-roots` needed `ca-certificates` | Partial |
| **Handshake & Epoch** | `oasp/hello` (profiles, `engine_epoch_id`, limits, models) | Lazy connect + epoch invalidation; no `ensure_ready()` for pre-turn UDS context window | Partial |
| **Context Tree (`ctx.*`)** | `ctx.fork`, `inspect`, `pin`/`unpin`, `hint` (`active`/`tool_wait`/`prefetch`/`cold`), `drop(cascade)` | Implicit linear `output_ctx_id` map + `-32010` retry + `ToolWait`; never called `fork`/`pin`/`unpin`/`drop`/`Prefetch`/`Cold` | Minimal |
| **Task Submit & Events** | `idempotency_key`, `group_id`, `schedule`, `cache`, `generation` (`seed`, `output_constraint`), `acl`, lifecycle events, `timing`, `kv_tier` | Hardcoded `None` for `idempotency_key`, `group_id`, `pin_ttl_ms`, `on_complete`, `seed`, `output_constraint`, `acl`; dropped `timing`/`kv_tier` | Partial |
| **Task Control (`task.*`)** | `task.cancel`, `task.attach(after_seq)` + `-32013`, `task.reprioritize` *(L2: `pause`/`resume`)* | Dropping `ChatStream` left GPU decoding until `max_output_tokens`; no `attach` or `reprioritize` | Missing |
| **Scheduling (`oasp.sched.v1`)** | 5 workload classes, priority `0..=255`, split TTFT/completion deadlines, `deadline_policy`, `preemptible`, `effective_schedule` | Always sent `WorkloadClass::Agent`, `priority: None`; discarded `effective_schedule` | Missing |
| **Groups (`oasp.group.v1`)** | `group.create` (`all`/`race`/`quorum(k)`), `seal`, `status`, `cancel`, `group/event`, `shared_ctx_id`, `straggler_boost`, `-32014` | Zero references; peers/subagents coordinated only via local Tokio tasks | Missing |
| **Telemetry & Errors** | `engine/state`, `kv/residency`, `OaspHttpClient`; `-32013`/`-32014`/`-32021`/`-32022` | Push disabled (`0`/`None`); mapped `-32003/-32010/-32015/-32020/-32030` only | Missing/Partial |
| **Multimodal (`oasp.multimodal.v1`)** | `modality` (`llm`/`vlm`/`asr`/`tts`/`embed`), `ws_binary`/`blob://`/`shm://` | Inline base64 images on `Modality::Llm` only; ASR/TTS used REST, `EmbeddingProvider` unused | Minimal |

## Call-site schedule mapping (`oasp.sched.v1`)

| Octos call site | OASP `class` | `preemptible` | `cache.write` | Deadlines / policy |
| --- | --- | --- | --- | --- |
| Live voice turn (`LlmCallPolicy::FailFast`, `octos-ext-voice`) | `interactive` | `false` | `true` | `completion_deadline_ms` + `ttft_deadline_ms`, `abort_if_missed` / `drop_if_missed` |
| Interactive foreground user chat | `interactive` | `false` | `true` | `best_effort` (EDF slack boost when deadline set) |
| Routers, classifier, verifier, title/summary | `control` | `false` | `false` | Optional tight `ttft_deadline_ms`, `best_effort` |
| Multi-turn autonomous agent tool loop | `agent` | `false` | `true` | `best_effort` |
| Parallel peer/subagent fan-out (`peer_handoff`, `spawn`) | `batch` | `true` | `true` | Group `deadline_ms` or `best_effort` |
| Compaction summarization, memory extraction, background evals | `background` | `true` | `false` | `best_effort` |

## Phased rollout and implementation status

| Phase | PR / Commit | Scope landed on `main` |
| --- | --- | --- |
| **Phase 1** — L0 Core hardening | #4196 (`a849e4ada`) | `OaspCancelGuard` (`task.cancel` on stream drop), `idempotency_key` + `task.attach` reconnect replay & `-32013`/epoch handling, `output_constraint`/`seed`, `ensure_ready()` UDS probe, `-32021`/`-32022` mapping, `timing`/`kv_tier` metrics, `rustls-tls-webpki-roots` |
| **Phase 2** — L1 scheduling & `ctx.*` | #4197 (`ab9e7ad70`) | `ChatConfig.schedule` (`CallSchedule`), call-site schedule wiring, `LlmProvider::oasp_session()` through wrappers, `ctx.hint` (`ToolWait`/`Prefetch`/`Cold`), `ctx.pin`/`unpin`, `ctx.drop(cascade)`, `task.reprioritize`, principal/ACL & clamped-schedule logging |
| **Phase 3** — L1 groups & `ctx.fork` | #4198 (`a798b7820`) | `OaspGroupHandle` (`all`/`race`/`quorum(k)`, `group.seal`/`status`/`cancel`, `group/event`), `ctx.fork(WarmMode::Eager)` fan-out helper, task-local `group_id`/`ctx_id` scoping, `-32014` handling |
| **Phase 4** — Telemetry & multimodal | #4199 (`2c9031796`) | Opt-in `engine/state` + `kv/residency` push and `OaspHttpClient` telemetry snapshots; OASP `Modality::Embed`/`Asr`/`Tts` paths with HTTP fallback |

## Verification and follow-up

1. **Deterministic WS + UDS mock wire conformance (completed for Phases 1–4):** verified stream-drop `task.cancel`, disconnect `task.attach` replay & `-32013`/epoch rollover, all 5 `WorkloadClass` bands & `task.reprioritize`, `ctx.fork`/`pin`/`hint`/`drop(cascade)`, `group.create` (`all`/`race`/`quorum(k)` + `seal`/`cancel`/`-32014`), `output_constraint`, `ensure_ready()`, telemetry streams, and `Embed`/`Asr`/`Tts` RPCs, plus workspace compile/feature matrix and `ci-budget-check.py` (0 net test lines added in `octos`).
2. **Live end-to-end verification against `OminiX-API` (remaining):** assert server counters via `GET /v1/oasp/state` and `GET /v1/oasp/kv/stats` for mid-decode interrupt cancel (`cancellations_total`, `active_slots == 0`), shared-prefix fan-out (`prefix_cache_hits`, post-`ctx.drop` slab release), `race`/`quorum(k)` sibling cancellation, priority preemption & deadline fast-fail (`-32020`), live disconnect `task.attach` replay, `-32015` overflow compaction, and `-32021` overload failover.
3. **Open follow-ups:**
   - Decide whether `octos-ext-peers` fan-out and `AdaptiveRouter` hedging should auto-enable OASP `all`/`race` groups once live `OminiX-API` benchmarks confirm latency wins.
   - Track upstream `oasp-sdk-rs` `v0.2` for L2 `task.pause`/`task.resume`, `ctx.compose`, `Sec-WebSocket-Protocol: oasp.v1`, WS binary frames, typed `-32021`/`-32022`/`-32031`/`-32040` errors, and README policy naming (`all`/`race`/`quorum(k)`).

//! Durable monitor observation batches, reconcile pass, watch configs, and expiry sinks.

use super::*;

impl InProcessAgentOrchestrator {
    /// The session a monitor belongs to (`None` for an unknown id). Used to
    /// confine controls of a host-owned app peer's monitors to its host
    /// (UPCR-2026-035).
    pub(crate) fn monitor_session(&self, monitor_id: &str) -> Option<SessionKey> {
        self.state()
            .monitors
            .get(monitor_id)
            .map(|record| record.session_id.clone())
    }
}

/// #1977 — outcome of one delivered monitor observation at the DURABLE seam.
/// This is where the acceptance semantics live (and are tested): change
/// dedupe, flood control, and the wake enqueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MonitorBatchOutcome {
    /// First observation (no persisted baseline): the hash was recorded,
    /// NO wake — creating a monitor never burns a master turn.
    Baseline,
    /// Poll observation identical to the persisted baseline: no wake
    /// ("zero master turns while quiet").
    DedupedUnchanged,
    /// State change (poll) or stream batch: exactly one wake was enqueued
    /// (`queued == false` when it collapsed onto a pending duplicate).
    Fired { queued: bool },
    /// This batch pushed the fixed hour window over `max_events_per_hour`:
    /// the monitor auto-paused with a durable note and NO wake was enqueued
    /// for the batch ("never 1000 wakes").
    Flooded,
    /// codex round 2 — the wake's DURABLE persist failed (store write error).
    /// NOTHING was advanced: not the baseline, not the flood count, and the
    /// in-memory enqueue was rolled back. The event is NOT lost — a poll
    /// re-observes and re-fires next tick (with the count un-advanced, so it
    /// cannot spuriously flood-pause). The watcher keeps running.
    WakeUndelivered,
    /// Unknown / paused / expired / deleted monitor: observation dropped;
    /// the watcher should stop.
    NotActive,
}

impl InProcessAgentOrchestrator {
    /// #1977 — the DURABLE half of a monitor observation (the
    /// [`MonitorSink`] target). `lines` is the capped prompt payload;
    /// `observed` is the ACTUAL matched-event count (>= lines.len() when the
    /// per-batch cap elided some) used for flood accounting. Decides
    /// baseline/dedupe/flood, and on a genuine event enqueues the
    /// `External("monitor_fired")` master continuation.
    ///
    /// # Durability + ordering (codex round 1 + round 2)
    ///
    /// The wake is a DURABLE continuation, and the persist order is strictly:
    /// **wake continuation → baseline (`last_emit_hash`) → flood count**. NONE
    /// of the accounting (baseline, `fires_used`, OR the rate-window count)
    /// advances until the wake continuation is durably persisted. So every
    /// crash window is clean:
    /// - crash BEFORE the wake is durable → nothing advanced. A poll re-observes
    ///   the unchanged state and re-fires from scratch — with the flood count
    ///   NOT yet advanced, so it cannot spuriously cross the cap and auto-pause
    ///   (the round-2 bug: advancing the count before the wake let a
    ///   crash-then-restart re-fire double-count into a false flood, wedging the
    ///   monitor paused AND losing the event).
    /// - crash AFTER the wake is durable → the continuation is delivered on
    ///   restart; a re-fire collapses onto the same
    ///   `external/monitor_fired/<session>/<id>/<hash>` dedupe key and the count
    ///   matches. Exactly one delivery, no replay storm, no false flood.
    ///
    /// A wake-persist FAILURE (store write error) advances nothing and rolls the
    /// in-memory enqueue back ([`MonitorBatchOutcome::WakeUndelivered`]); the
    /// event re-fires next tick.
    pub(crate) fn handle_monitor_batch(
        &self,
        monitor_id: &str,
        lines: &[String],
        observed: usize,
    ) -> MonitorBatchOutcome {
        let now = now_ms();
        let batch_hash = monitor_batch_hash(lines);
        enum Phase1 {
            Flood {
                data_dir: Option<String>,
                session_id: SessionKey,
                name: String,
                window_count: u32,
                max_events_per_hour: u32,
            },
            Fire {
                data_dir: Option<String>,
                session_id: SessionKey,
                profile_id: String,
                name: String,
                goal_id: Option<String>,
                /// The number of events THIS observation contributes to the
                /// flood window. Stashed (not the resulting count) so phase 2
                /// RE-COMPUTES the window from the CURRENT record under the lock
                /// — a concurrent `monitor/resume` that reset the window in the
                /// unlocked gap is not clobbered by a stale stash (codex
                /// round 3, defect 2).
                events: u32,
            },
        }
        // Phase 1 (under lock): classify. Baseline / dedupe / empty are handled
        // + persisted here (they carry no wake). For the FIRE case we compute
        // the flood decision on a LOCAL rate-window copy but DO NOT persist the
        // advanced count — round 2 fix: the count must not move until the wake
        // is durable, or a crash-then-restart re-fire double-counts into a
        // false flood. Only the FLOOD case (terminal, no wake, idempotent)
        // persists its count here.
        let phase1 = {
            let mut state = self.state();
            let store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return MonitorBatchOutcome::NotActive;
            };
            if record.status != "active" {
                return MonitorBatchOutcome::NotActive;
            }
            let is_poll = record.mode == "poll";
            if is_poll && record.last_emit_hash.as_deref() == Some(batch_hash.as_str()) {
                return MonitorBatchOutcome::DedupedUnchanged;
            }
            if is_poll && record.last_emit_hash.is_none() {
                record.last_emit_hash = Some(batch_hash.clone());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                return MonitorBatchOutcome::Baseline;
            }
            if lines.is_empty() {
                // Poll transition TO empty (condition cleared): move the
                // baseline silently — an empty observation is not an event.
                record.last_emit_hash = Some(batch_hash.clone());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                return MonitorBatchOutcome::Baseline;
            }
            // Flood accounting: count ACTUAL observed events (blocker 7), not
            // the collapsed payload length, so `max_events_per_hour` is honest.
            // The decision is computed on a LOCAL copy; the record's persisted
            // count is NOT touched on the fire path.
            let mut window = MonitorRateWindow {
                window_start_ms: record.rate_window_start_ms,
                window_count: record.rate_window_count,
            };
            let events = u32::try_from(observed.max(lines.len())).unwrap_or(u32::MAX);
            let decision = window.record(events, now, record.max_events_per_hour);
            if matches!(decision, MonitorRateDecision::Flooded { .. }) {
                // Flood is terminal (no wake) and idempotent (a re-flood
                // re-pauses), so persisting the advanced count + paused status
                // here is crash-safe.
                record.rate_window_start_ms = window.window_start_ms;
                record.rate_window_count = window.window_count;
                record.status = "paused".into();
                record.pause_reason = Some("flooded".into());
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
                Phase1::Flood {
                    data_dir: record.data_dir.clone(),
                    session_id: record.session_id.clone(),
                    name: record.name.clone(),
                    window_count: window.window_count,
                    max_events_per_hour: record.max_events_per_hour,
                }
            } else {
                Phase1::Fire {
                    data_dir: record.data_dir.clone(),
                    session_id: record.session_id.clone(),
                    profile_id: record.profile_id.clone(),
                    name: record.name.clone(),
                    goal_id: record.goal_id.clone(),
                    events,
                }
            }
        };
        let (data_dir, session_id, profile_id, name, goal_id, events) = match phase1 {
            Phase1::Flood {
                data_dir,
                session_id,
                name,
                window_count,
                max_events_per_hour,
            } => {
                // Durable note ("no silent caps"): the master learns WHY the
                // monitor went quiet on its next turn.
                self.stage_monitor_note(
                    data_dir.as_deref(),
                    &session_id,
                    &format!(
                        "monitor `{name}` ({monitor_id}) AUTO-PAUSED (flood control): \
                         {window_count} events in the last hour exceeded \
                         max_events_per_hour={max_events_per_hour}. Resume it with \
                         monitor/resume once the source calms down."
                    ),
                );
                return MonitorBatchOutcome::Flooded;
            }
            Phase1::Fire {
                data_dir,
                session_id,
                profile_id,
                name,
                goal_id,
                events,
            } => (data_dir, session_id, profile_id, name, goal_id, events),
        };

        let mut preview = lines.join("\n");
        if preview.len() > MONITOR_LINES_PREVIEW_CAP {
            octos_core::truncate_utf8(&mut preview, MONITOR_LINES_PREVIEW_CAP, " [...]");
        }
        let mut request = external_request(
            MONITOR_FIRED_GROUP,
            session_id.to_string(),
            profile_id.clone(),
            MONITOR_FIRED_EXTERNAL_KIND,
        )
        .with_metadata(MONITOR_META_ID, monitor_id.to_owned())
        .with_metadata(MONITOR_META_NAME, name.clone())
        // Report the ACTUAL observed count (blocker 7), not the capped payload.
        .with_metadata(
            MONITOR_META_LINE_COUNT,
            observed.max(lines.len()).to_string(),
        )
        .with_metadata(MONITOR_META_LINES_PREVIEW, preview);
        if let Some(goal_id) = goal_id {
            request = request.with_metadata(MONITOR_META_GOAL_ID, goal_id);
        }
        request = request.with_dedupe_key(monitor_fired_dedupe_key(
            &session_id,
            monitor_id,
            &batch_hash,
        ));
        // Phase 2 (under lock): durable wake FIRST (CHECKED, via the REAL
        // `persist_continuation_queued_checked` path). Only once the wake is
        // durable do we advance the baseline and RE-COMPUTE the flood count from
        // the CURRENT record — both after the wake (codex round 2), and the
        // count re-read (not a stale phase-1 stash) so a concurrent
        // `monitor/resume` that reset the window in the unlocked gap is not
        // clobbered (codex round 3, defect 2). On a persist FAILURE we roll the
        // in-memory enqueue back and advance NOTHING; the event re-fires (poll)
        // or is re-injected (stream).
        let queued = {
            let mut state = self.state();
            let store = state.supervisor_store.clone();
            let enqueue_outcome = state.continuations.enqueue(request);
            let durable = match &enqueue_outcome {
                // A Duplicate collapsed onto an ALREADY-persisted wake (this
                // call or a restart re-fire): it is already durable.
                MasterContinuationEnqueueOutcome::Duplicate { .. } => true,
                MasterContinuationEnqueueOutcome::Queued(continuation) => {
                    // `persist_continuation_queued_checked` itself honours the
                    // round-2 test hook (returns a real Err), so this exercises
                    // the genuine error path, not a parallel forced branch.
                    match persist_continuation_queued_checked(&mut state, continuation) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::error!(
                                ?err,
                                monitor_id,
                                "monitor wake durable persist failed; rolling back enqueue \
                                 (event will re-fire / re-inject, no accounting advanced)"
                            );
                            cancel_pending_continuation(&mut state, &continuation.dedupe_key);
                            false
                        }
                    }
                }
            };
            if !durable {
                return MonitorBatchOutcome::WakeUndelivered;
            }
            // Wake is durable → advance baseline, then RE-COMPUTE the flood
            // window from the CURRENT record + this observation's events (never
            // a stale stash), in one record persist.
            if let Some(record) = state.monitors.get_mut(monitor_id) {
                record.last_emit_hash = Some(batch_hash.clone());
                record.last_fired_at_ms = Some(now);
                record.fires_used = record.fires_used.saturating_add(1);
                let mut window = MonitorRateWindow {
                    window_start_ms: record.rate_window_start_ms,
                    window_count: record.rate_window_count,
                };
                // Single watcher per monitor ⇒ no concurrent fires; a resume
                // only RESETS (lowers) the count, so this recompute can never
                // exceed the cap when phase 1 decided fire — hence no re-check.
                let _ = window.record(events, now, record.max_events_per_hour);
                record.rate_window_start_ms = window.window_start_ms;
                record.rate_window_count = window.window_count;
                record.updated_at_ms = now;
                persist_monitor_state_with_store(store.as_ref(), record);
            }
            matches!(enqueue_outcome, MasterContinuationEnqueueOutcome::Queued(_))
        };
        // Stage the matched lines for prompt injection at the woken master's
        // turn start (goal-progress-notes idiom, monitor sidecar) AFTER the
        // durable enqueue, so a crash before this leaves the durable
        // continuation (whose metadata preview carries the lines) to deliver.
        for line in lines {
            self.stage_monitor_note(
                data_dir.as_deref(),
                &session_id,
                &format!("[{name}] {line}"),
            );
            // #2019 — SECOND consumer: the human. The wake above is untouched
            // (same continuation, same dedupe key, same ordering); this is a
            // purely additive, best-effort tap so the user can SEE what the
            // model was woken by instead of watching a silent session. Routed
            // on the monitor's OWNING session — never the client's focused one
            // — and attributed to the monitor. Never fed back into model
            // context: the model's view is the note above plus the
            // continuation metadata, exactly as before.
            crate::autonomy::human_events::emit_background_activity(
                crate::autonomy::human_events::background_activity(
                    &session_id,
                    Some(profile_id.as_str()),
                    crate::autonomy::human_events::ORIGIN_KIND_MONITOR,
                    monitor_id,
                    Some(name.as_str()),
                    line.clone(),
                ),
            );
        }
        MonitorBatchOutcome::Fired { queued }
    }

    /// #1977 — expiry + desired-watcher-set pass, run by the global drain
    /// every tick. Expires overdue non-persistent monitors (durable note,
    /// terminal persist) and returns the watch configs for every ACTIVE
    /// monitor — [`crate::autonomy::monitor_runtime::MonitorProcessRuntime::reconcile`]
    /// converges the live watcher set onto it. Because the pass is pure
    /// convergence, running it at boot IS the re-arm (loops' boot re-arm
    /// precedent) and running it after a watcher death IS the self-heal.
    pub(crate) fn monitor_reconcile_pass(&self) -> Vec<MonitorWatchConfig> {
        let now = now_ms();
        let mut expired: Vec<(Option<String>, SessionKey, String, MonitorExpiredEvent)> =
            Vec::new();
        let mut desired = Vec::new();
        {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            for record in state.monitors.values_mut() {
                if record.status == "active"
                    && !record.persistent
                    && record.expires_at_ms.is_some_and(|at| at <= now)
                {
                    record.status = "expired".into();
                    record.updated_at_ms = now;
                    persist_monitor_state_with_store(supervisor_store.as_ref(), record);
                    expired.push((
                        record.data_dir.clone(),
                        record.session_id.clone(),
                        format!(
                            "monitor `{}` ({}) EXPIRED after its timeout and was disarmed. \
                             Re-create it if the watch is still needed.",
                            record.name, record.monitor_id
                        ),
                        monitor_expired_event(record, "timeout"),
                    ));
                    continue;
                }
                if record.status == "active" {
                    desired.push(monitor_watch_config(record));
                }
            }
        }
        // Notes and wire frames go out AFTER the state lock is dropped: both
        // sinks are best-effort taps over a transition that is already
        // durable, and must never run (or fail) under the lock.
        for (data_dir, session_id, note, event) in expired {
            self.stage_monitor_note(data_dir.as_deref(), &session_id, &note);
            emit_monitor_expired(event);
        }
        desired
    }

    /// #1977 — non-persistent expiry reported by the watcher's own deadline
    /// (the in-task twin of the reconcile sweep; whichever fires first wins,
    /// the other is a no-op on the already-terminal status).
    pub(crate) fn expire_monitor(&self, monitor_id: &str, reason: &str) {
        let (note, event) = {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return;
            };
            if record.status != "active" {
                return;
            }
            record.status = "expired".into();
            record.updated_at_ms = now_ms();
            persist_monitor_state_with_store(supervisor_store.as_ref(), record);
            (
                (
                    record.data_dir.clone(),
                    record.session_id.clone(),
                    format!(
                        "monitor `{}` ({}) EXPIRED ({reason}) and was disarmed.",
                        record.name, record.monitor_id
                    ),
                ),
                monitor_expired_event(record, reason),
            )
        };
        // Same post-lock discipline as the reconcile sweep: the transition is
        // already durable, the taps are best-effort.
        self.stage_monitor_note(note.0.as_deref(), &note.1, &note.2);
        emit_monitor_expired(event);
    }

    /// #1977 — a STREAM probe's child process exited. Pause (not delete):
    /// respawning a crashing probe in a loop would be a process-spawn storm,
    /// and the exit may be meaningful (the watched source ended). The
    /// durable note tells the master; `monitor/resume` re-arms a fresh
    /// process via the reconcile pass (a monitor whose deadline has already
    /// passed is refused instead — #2367).
    pub(crate) fn pause_monitor_on_process_exit(&self, monitor_id: &str, exit_code: Option<i32>) {
        let note = {
            let mut state = self.state();
            let supervisor_store = state.supervisor_store.clone();
            let Some(record) = state.monitors.get_mut(monitor_id) else {
                return;
            };
            if record.status != "active" || record.mode != "stream" {
                return;
            }
            record.status = "paused".into();
            record.pause_reason = Some("process_exited".into());
            record.updated_at_ms = now_ms();
            persist_monitor_state_with_store(supervisor_store.as_ref(), record);
            (
                record.data_dir.clone(),
                record.session_id.clone(),
                format!(
                    "monitor `{}` ({}) stream probe exited (code {}); monitor PAUSED. \
                     Resume it to spawn a fresh probe (an expired monitor must be \
                     re-created instead).",
                    record.name,
                    record.monitor_id,
                    exit_code.map_or("unknown".to_owned(), |code| code.to_string())
                ),
            )
        };
        self.stage_monitor_note(note.0.as_deref(), &note.1, &note.2);
    }

    /// Best-effort durable monitor note (never blocks the wake path on
    /// note I/O failures — the metadata preview still reaches the prompt).
    fn stage_monitor_note(&self, data_dir: Option<&str>, session_id: &SessionKey, message: &str) {
        let Some(data_dir) = data_dir else {
            return;
        };
        if let Err(err) = append_monitor_note(Path::new(data_dir), &session_id.0, message) {
            tracing::warn!(session = %session_id, error = %err, "monitor note append failed");
        }
    }
}

/// #1977 — build the process-side watch config from a durable record.
pub(super) fn monitor_watch_config(record: &AutonomyMonitorRecord) -> MonitorWatchConfig {
    let mode = if record.mode == "stream" {
        MonitorMode::Stream
    } else {
        MonitorMode::Poll {
            interval_secs: record.interval_seconds.unwrap_or(3),
        }
    };
    MonitorWatchConfig {
        monitor_id: record.monitor_id.clone(),
        argv: record.argv.clone(),
        filter_regex: record.filter_regex.clone(),
        batch_ms: record.batch_ms,
        mode,
        expires_at: record.expires_at_ms.and_then(|at_ms| {
            u64::try_from(at_ms)
                .ok()
                .map(|at_ms| UNIX_EPOCH + Duration::from_millis(at_ms))
        }),
        cwd: record.cwd.as_ref().map(PathBuf::from),
        sandbox: monitor_sandbox_config(record),
    }
}

/// #1983 — resolve the sandbox config for the monitor's OWNING session.
///
/// The durable record carries `profile_id`; we read that profile's sandbox
/// config from the SAME profile registry the session runtime uses. When the
/// profile cannot be loaded (registry missing/corrupt/unknown profile) we
/// fail CLOSED: the probe runs under a `SandboxUnavailable` refusal instead
/// of silently running at host-user authority. `fail_closed` is forced ON so
/// an Auto host without any backend ALSO refuses rather than degrading the
/// probe to unconfined execution.
pub(super) fn monitor_sandbox_config(record: &AutonomyMonitorRecord) -> octos_agent::SandboxConfig {
    // A monitor runs for a session that is not a chat (a chat has no goal
    // tools), so like that session's shell it never sees any profile's chat
    // folders (UPCR-2026-R1EFC56A3).
    octos_agent::SandboxConfig {
        hidden_folders: Some(crate::runtime::chat_workspace::reserved_folders()),
        ..profile_monitor_sandbox_config(record)
    }
}

pub(super) fn profile_monitor_sandbox_config(
    record: &AutonomyMonitorRecord,
) -> octos_agent::SandboxConfig {
    use octos_agent::SandboxConfig;
    let Some(root) = monitor_profile_registry_root(record) else {
        return SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        };
    };
    let Ok(store) = crate::profiles::ProfileStore::open(&root, &root) else {
        return SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        };
    };
    match store.get(&record.profile_id) {
        Ok(Some(profile)) => SandboxConfig {
            fail_closed: true,
            ..profile.config.sandbox
        },
        _ => SandboxConfig {
            fail_closed: true,
            ..SandboxConfig::default()
        },
    }
}

/// Locate the profile registry root for a monitor record. The durable record
/// stores `data_dir` (`<root>/profiles/<id>/data`); walking up to the dir
/// containing `profiles` recovers the shared root, mirroring the escalation
/// notifier's `registry_root_for` resolution. `None` when the record has no
/// data_dir (legacy records) — the caller then fails closed.
pub(super) fn monitor_profile_registry_root(record: &AutonomyMonitorRecord) -> Option<PathBuf> {
    let data_dir = record.data_dir.as_deref()?;
    let mut dir = PathBuf::from(data_dir);
    loop {
        if dir.join("profiles").is_dir() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// #1977 — the production [`MonitorSink`]: delegates every watcher report to
/// the process-global orchestrator's durable seam.
pub(crate) struct OrchestratorMonitorSink;

impl MonitorSink for OrchestratorMonitorSink {
    fn monitor_batch(
        &self,
        monitor_id: &str,
        lines: &[String],
        observed: usize,
    ) -> MonitorBatchDirective {
        match default_agent_orchestrator().handle_monitor_batch(monitor_id, lines, observed) {
            MonitorBatchOutcome::Flooded | MonitorBatchOutcome::NotActive => {
                MonitorBatchDirective::Stop
            }
            MonitorBatchOutcome::Baseline
            | MonitorBatchOutcome::DedupedUnchanged
            | MonitorBatchOutcome::Fired { .. } => MonitorBatchDirective::Delivered,
            // codex round 3/4 (defect 1) — a wake-persist failure did NOT
            // deliver the event: the watcher must re-deliver it (stream HOLDS
            // the batch verbatim and re-submits; poll re-observes next cycle),
            // so the event is never lost.
            MonitorBatchOutcome::WakeUndelivered => MonitorBatchDirective::Retry,
        }
    }

    fn monitor_deadline(&self, monitor_id: &str) {
        default_agent_orchestrator().expire_monitor(monitor_id, "timeout");
    }

    fn monitor_process_exited(&self, monitor_id: &str, exit_code: Option<i32>) {
        default_agent_orchestrator().pause_monitor_on_process_exit(monitor_id, exit_code);
    }
}

/// #2080 — the `monitor/expired` wire tap. The two expiry transition sites
/// ([`InProcessAgentOrchestrator::monitor_reconcile_pass`] and
/// [`InProcessAgentOrchestrator::expire_monitor`]) sit deep in the runtime
/// with no handle to the transport, so — same rationale as the
/// `background/activity` human sink (#2019) and `default_agent_orchestrator`
/// itself — the event is handed to a process-global, best-effort sink the
/// `api` surface installs once at serve boot.
///
/// Invariants mirror the human sink's: emission is ADDITIVE (the durable
/// status transition + note are already done when this runs), must NEVER
/// block or fail the producer (a missing sink degrades to a dropped event —
/// the durable record remains the source of truth), and fires exactly once
/// per active→expired transition because both sites no-op on an
/// already-terminal status. Note `monitor/resume` re-arms an expired monitor
/// (pre-existing semantics this tap does not change — resume never touches
/// `expires_at_ms`, so a resumed-past-due monitor re-expires on the next
/// sweep), and that re-expiry is a NEW transition with its own frame.
pub(crate) type MonitorExpiredSink = Arc<dyn Fn(MonitorExpiredEvent) + Send + Sync>;

pub(super) fn monitor_expired_sink_slot() -> &'static StdMutex<Option<MonitorExpiredSink>> {
    static SLOT: OnceLock<StdMutex<Option<MonitorExpiredSink>>> = OnceLock::new();
    SLOT.get_or_init(|| StdMutex::new(None))
}

/// Install the process-global `monitor/expired` sink. Called once by the
/// `api` surface at serve boot; the implementation MUST NOT block (a
/// bounded-channel `try_send`), since one producer is a watcher task.
pub(crate) fn set_monitor_expired_sink(sink: MonitorExpiredSink) {
    let mut slot = lock_unpoisoned(monitor_expired_sink_slot());
    *slot = Some(sink);
}

/// Rolling window for the per-session admission budget on the
/// `monitor/expired` sink (#2498). The sink queue is process-global and
/// bounded while its producers are not, so — exactly like the
/// `background/activity` human sink's per-origin budget (#2019) — a
/// pathological expiry storm in one session must not crowd other sessions'
/// frames out of the queue.
pub(crate) const MONITOR_EXPIRED_WINDOW: Duration = Duration::from_secs(60);
/// Max frames admitted per owning session per [`MONITOR_EXPIRED_WINDOW`].
/// Expiry is a once-per-active→expired-transition lifecycle event, so this
/// sits far above legitimate traffic (`MAX_MONITORS_PER_SESSION` per
/// session, each re-expiring only via an explicit re-arm).
pub(crate) const MONITOR_EXPIRED_MAX_PER_WINDOW: u32 = 40;

pub(super) fn monitor_expired_budget_slot() -> &'static StdMutex<HashMap<String, OriginBudget>> {
    static BUDGETS: OnceLock<StdMutex<HashMap<String, OriginBudget>>> = OnceLock::new();
    BUDGETS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Hand a `monitor/expired` event to the installed sink. Best-effort: no
/// sink (or a poisoned slot) drops the event with a trace line — the durable
/// status transition has already happened, so nothing is lost for the model.
///
/// Admission is budgeted per owning session with the same rolling-window
/// state machine as the human sink: the first over-budget frame per window
/// raises ONE warn line, every suppressed frame bumps the
/// `ws.monitor_expired.budget_drop` counter, and the durable transition +
/// session note are unaffected either way. Unlike the human sink there is
/// no in-band marker row — the wire shape is a typed lifecycle frame, not a
/// free-text stream — so the warn line and the counter carry the
/// visibility instead.
pub(super) fn emit_monitor_expired(event: MonitorExpiredEvent) {
    let sink = lock_unpoisoned(monitor_expired_sink_slot()).clone();
    let Some(sink) = sink else {
        tracing::trace!(
            monitor_id = %event.monitor_id,
            "monitor/expired dropped: no sink installed"
        );
        return;
    };
    // Check the sink BEFORE the budget so unsinked builds (`octos chat`,
    // unit tests) never touch the budget map — mirrors the human sink's
    // early-out.
    let decision = {
        let key = event.session_id.0.clone();
        let mut budgets = lock_unpoisoned(monitor_expired_budget_slot());
        cap_admit(
            &mut budgets,
            &key,
            Instant::now(),
            MONITOR_EXPIRED_WINDOW,
            MONITOR_EXPIRED_MAX_PER_WINDOW,
        )
    };
    match decision {
        CapDecision::Admit { .. } => sink(event),
        CapDecision::Marker { dropped } => {
            metrics::counter!("ws.monitor_expired.budget_drop").increment(1);
            tracing::warn!(
                session = %event.session_id.0,
                monitor_id = %event.monitor_id,
                dropped,
                "monitor/expired suppressed: session exceeded its per-window sink \
                 budget; durable transitions and notes are unaffected"
            );
        }
        CapDecision::Drop => {
            metrics::counter!("ws.monitor_expired.budget_drop").increment(1);
            tracing::debug!(
                session = %event.session_id.0,
                monitor_id = %event.monitor_id,
                "monitor/expired suppressed: session budget already marked this window"
            );
        }
    }
}

pub(super) fn ensure_monitor_scope(
    record: &AutonomyMonitorRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::MONITOR_POLICY_DENIED,
        "monitor",
        ("monitor_id", &record.monitor_id),
        &record.profile_id,
        &record.session_id,
        requested_session_id,
        profile_id,
    )
}

pub(super) fn restore_monitor_from_group(
    state: &mut AutonomyRuntimeState,
    group: &SupervisedGroupRecord,
) {
    let md = MetaReader(&group.metadata);
    let (Some(session_id), Some(profile_id), Some(monitor_id)) = (
        md.str("session_id"),
        md.str("profile_id"),
        md.str("monitor_id"),
    ) else {
        return;
    };
    let argv: Vec<String> = group
        .metadata
        .get("argv")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if argv.is_empty() {
        return;
    }
    use crate::autonomy::monitor_runtime::{
        MONITOR_DEFAULT_BATCH_MS, MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR,
    };
    let record = AutonomyMonitorRecord {
        monitor_id: monitor_id.to_owned(),
        session_id: SessionKey(session_id.to_owned()),
        profile_id: profile_id.to_owned(),
        name: md.string_or("name", monitor_id),
        argv,
        filter_regex: md.string("filter_regex"),
        mode: md.string_or("mode", "poll"),
        interval_seconds: md.u64("interval_seconds"),
        batch_ms: md.u32_or("batch_ms", MONITOR_DEFAULT_BATCH_MS),
        max_events_per_hour: md.u32_or("max_events_per_hour", MONITOR_DEFAULT_MAX_EVENTS_PER_HOUR),
        persistent: md.bool("persistent").unwrap_or(false),
        status: md.string_or("status", "paused"),
        pause_reason: md.string("pause_reason"),
        goal_id: md.string("goal_id"),
        cwd: md.string("cwd"),
        data_dir: md.string("data_dir"),
        last_emit_hash: md.string("last_emit_hash"),
        rate_window_start_ms: md.i64("rate_window_start_ms").unwrap_or(0),
        rate_window_count: md.u32_or("rate_window_count", 0),
        last_fired_at_ms: md.i64("last_fired_at_ms"),
        fires_used: md.u32_or("fires_used", 0),
        expires_at_ms: md.i64("expires_at_ms"),
        created_at_ms: md.ms_or("created_at_ms", group.created_at_ms),
        updated_at_ms: md.ms_or("updated_at_ms", group.updated_at_ms),
    };
    state.next_monitor_seq = state
        .next_monitor_seq
        .max(sequence_suffix(&record.monitor_id));
    state.monitors.insert(record.monitor_id.clone(), record);
}

/// A monitor's group metadata is a complete snapshot for
/// last-write-wins restore.
pub(super) fn persist_monitor_state(state: &AutonomyRuntimeState, record: &AutonomyMonitorRecord) {
    persist_monitor_state_with_store(state.supervisor_store.as_ref(), record);
}

pub(super) fn persist_monitor_state_with_store(
    store: Option<&SupervisorStore>,
    record: &AutonomyMonitorRecord,
) {
    let Some(store) = store else {
        return;
    };
    let now = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(autonomy_monitor_group_id(record), now);
    group.parent_session_id = Some(record.session_id.to_string());
    group.objective = Some(record.name.clone());
    group.status = if record.status == "deleted" || record.status == "expired" {
        GroupStatus::Completed
    } else {
        GroupStatus::Running
    };
    group.updated_at_ms = now;
    meta!(
        group.metadata,
        AUTONOMY_RECORD_KIND => AUTONOMY_RECORD_MONITOR,
        "session_id" => record.session_id.to_string(),
        "profile_id" => record.profile_id,
        "monitor_id" => record.monitor_id,
        "name" => record.name,
        "argv" => record.argv,
        "filter_regex" => record.filter_regex,
        "mode" => record.mode,
        "interval_seconds" => record.interval_seconds,
        "batch_ms" => record.batch_ms,
        "max_events_per_hour" => record.max_events_per_hour,
        "persistent" => record.persistent,
        "status" => record.status,
        "pause_reason" => record.pause_reason,
        "goal_id" => record.goal_id,
        "cwd" => record.cwd,
        "data_dir" => record.data_dir,
    );
    // The first poll after re-arm compares against the persisted baseline
    // so an unchanged value cannot wake the master.
    meta!(
        group.metadata,
        "last_emit_hash" => record.last_emit_hash,
        "rate_window_start_ms" => record.rate_window_start_ms,
        "rate_window_count" => record.rate_window_count,
        "last_fired_at_ms" => record.last_fired_at_ms,
        "fires_used" => record.fires_used as u64,
        "expires_at_ms" => record.expires_at_ms,
        "created_at_ms" => record.created_at_ms,
        "updated_at_ms" => record.updated_at_ms,
    );
    let event_id = format!(
        "autonomy_monitor_state:{}:{}",
        group.group_id,
        unique_event_suffix()
    );
    store.spawn_best_effort(move |store| {
        let _ = store.append_event(event_id, SupervisorEvent::GroupRegistered { group });
    });
}

pub(super) fn autonomy_monitor_group_id(record: &AutonomyMonitorRecord) -> String {
    format!(
        "autonomy-monitor:{}:{}",
        record.session_id, record.monitor_id
    )
}

/// The notification bridge deserializes this snapshot directly as
/// UiMonitorRecord.
pub(super) fn autonomy_monitor_json(record: &AutonomyMonitorRecord) -> Value {
    json!({
        "monitor_id": record.monitor_id,
        "session_id": record.session_id,
        "profile_id": record.profile_id,
        "name": record.name,
        "argv": record.argv,
        "filter_regex": record.filter_regex,
        "mode": record.mode,
        "interval_seconds": record.interval_seconds,
        "batch_ms": record.batch_ms,
        "max_events_per_hour": record.max_events_per_hour,
        "persistent": record.persistent,
        "status": record.status,
        "pause_reason": record.pause_reason,
        "goal_id": record.goal_id,
        "last_fired_at_ms": record.last_fired_at_ms,
        "fires_used": record.fires_used,
        "expires_at_ms": record.expires_at_ms,
        "created_at_ms": record.created_at_ms,
        "updated_at_ms": record.updated_at_ms,
    })
}

pub(super) fn monitor_expired_event(
    record: &AutonomyMonitorRecord,
    reason: &str,
) -> MonitorExpiredEvent {
    MonitorExpiredEvent {
        session_id: record.session_id.clone(),
        profile_id: Some(record.profile_id.clone()),
        monitor_id: record.monitor_id.clone(),
        monitor_state: serde_json::from_value(autonomy_monitor_json(record)).ok(),
        status: Some(record.status.clone()),
        expired_at_ms: Some(record.updated_at_ms),
        reason: Some(reason.to_owned()),
    }
}

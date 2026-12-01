//! Cron service that fires scheduled jobs into the message bus.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use eyre::{Result, WrapErr};
use octos_core::InboundMessage;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::cron_types::{CronJob, CronMode, CronOrigin, CronPayload, CronSchedule, CronStore};

/// Serve-only delivery adapter. Returning `Ok(())` means the exact session's
/// durable continuation queue accepted the occurrence; a later turn failure
/// does not re-fire it. The gateway's ordinary mpsc path is unchanged.
#[async_trait::async_trait]
pub trait CronDelivery: Send + Sync {
    async fn deliver(&self, job: &CronJob) -> Result<(), String>;
}

const MAX_DELIVERY_ATTEMPTS: u32 = 5;
const DELIVERY_RETRY_DELAY_MS: i64 = 15 * 60 * 1000;

/// Service that manages and executes cron jobs.
pub struct CronService {
    store_path: PathBuf,
    store: Mutex<CronStore>,
    inbound_tx: mpsc::Sender<InboundMessage>,
    delivery: Option<std::sync::Arc<dyn CronDelivery>>,
    delivery_in_flight: Mutex<std::collections::HashSet<(String, i64)>>,
    running: AtomicBool,
    timer_handle: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    /// Shutdown notification: every sleeper task in `arm_timer`
    /// `tokio::select!`s on this `Notify` alongside its
    /// `tokio::time::sleep`. A single `notify_waiters()` call from
    /// `shutdown_signal` / `stop` wakes ALL pending sleepers at once
    /// so they drop their self-held `Arc<CronService>` immediately
    /// rather than waiting out the (possibly long) `delay_ms`. This
    /// is the round-3 codex fix for the arm_timer-vs-shutdown race
    /// that lets a sleeper get installed AFTER `running=false`: even
    /// when that happens, the notify wakes the sleeper on its next
    /// poll and the Arc releases without a delay_ms-long tail.
    shutdown_notify: tokio::sync::Notify,
}

/// Terse by design: the orchestrator holds an `Arc<CronService>` inside a
/// `#[derive(Debug)]` struct, and dumping the whole job store — every scheduled
/// message, channel and chat id — into a state dump is not something a debug
/// print should do. The store path is enough to identify which service this is.
impl std::fmt::Debug for CronService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CronService")
            .field("store_path", &self.store_path)
            .field("running", &self.running.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl CronService {
    /// Create a new cron service, loading persisted jobs from disk.
    pub fn new(store_path: impl AsRef<Path>, inbound_tx: mpsc::Sender<InboundMessage>) -> Self {
        let store_path = store_path.as_ref().to_path_buf();
        // #2005 — never silently start empty on a corrupt store; see
        // `load_store_or_quarantine`.
        let store = load_store_or_quarantine(&store_path);

        Self {
            store_path,
            store: Mutex::new(store),
            inbound_tx,
            delivery: None,
            delivery_in_flight: Mutex::new(std::collections::HashSet::new()),
            running: AtomicBool::new(false),
            timer_handle: tokio::sync::Mutex::new(None),
            shutdown_notify: tokio::sync::Notify::new(),
        }
    }

    /// Create a serve cron service whose delivery is acknowledged by the
    /// session continuation queue rather than an mpsc sender with no receiver.
    pub fn new_with_delivery(
        store_path: impl AsRef<Path>,
        delivery: std::sync::Arc<dyn CronDelivery>,
    ) -> Self {
        let (inbound_tx, _unused) = mpsc::channel(1);
        let mut service = Self::new(store_path, inbound_tx);
        service.delivery = Some(delivery);
        service
    }

    /// Start the cron service: recompute next runs and arm the timer.
    pub fn start(self: &std::sync::Arc<Self>) {
        self.running.store(true, Ordering::Relaxed);
        let now_ms = Utc::now().timestamp_millis();

        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let mut invalid = false;
            for job in &mut store.jobs {
                let was_enabled = job.enabled;
                if job.enabled && job.state.next_run_at_ms.is_none() {
                    job.compute_next_run(now_ms);
                }
                invalid |= job.disable_invalid_timestamps() || (was_enabled && !job.enabled);
            }
            if invalid && let Err(error) = persist_store_locked(&self.store_path, &store) {
                // Keep quarantined work disabled in memory even when disk is unavailable.
                warn!(%error, "failed to persist invalid cron timestamps; restart will retry quarantine");
            }
        }

        self.arm_timer();
        info!("cron service started");
    }

    /// Stop the cron service, cancelling any pending timer.
    pub async fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        // Wake every pending sleeper in `arm_timer` so they release
        // their self-held `Arc<CronService>` immediately. Without
        // this, a sleeper that started after the running flag flipped
        // (but before `try_lock` succeeded) would self-Arc-pin the
        // service for `delay_ms`.
        self.shutdown_notify.notify_waiters();
        let mut handle = self.timer_handle.lock().await;
        if let Some(h) = handle.take() {
            h.abort();
        }
        info!("cron service stopped");
    }

    /// Whether the service is currently armed (i.e. `start()` has been
    /// called and no shutdown signal has fired). Used by lifecycle
    /// tests that need to observe the post-`Drop` shutdown signal
    /// without racing the timer task's terminal Arc release.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Synchronous shutdown signal. Sets `running = false` so the
    /// timer's reschedule chain (`arm_timer` → `on_timer` → `arm_timer`)
    /// terminates on its next tick, and attempts a non-blocking abort
    /// of the currently-armed `JoinHandle` so the in-flight
    /// `tokio::time::sleep` does not delay shutdown.
    ///
    /// Intended for `Drop` impls and other sync contexts that hold the
    /// final `Arc<CronService>` (e.g. profile-scope runtime drop). The
    /// async [`Self::stop`] remains the preferred path when an `await`
    /// is available because it acquires the timer mutex deterministically.
    ///
    /// The non-blocking `try_lock` path is best-effort: if another
    /// caller is mutating `timer_handle` at the exact moment of drop,
    /// we leave the abort to the runtime tear-down. The `running` flag
    /// is the durable signal — once it flips, the next reschedule
    /// breaks the chain and the timer task drops its self-held
    /// `Arc<CronService>`, allowing the service to deallocate.
    pub fn shutdown_signal(&self) {
        self.running.store(false, Ordering::Relaxed);
        // Wake every pending sleeper in `arm_timer`. `notify_waiters`
        // does NOT race the running-flag check — even if a new
        // sleeper gets installed after the flag flipped (the
        // `arm_timer` task held the timer_handle lock when shutdown
        // ran, then proceeded to spawn its sleeper), that sleeper's
        // `tokio::select!` arm wakes on this notify and short-circuits
        // before its self-held `Arc<CronService>` is held for the
        // long `delay_ms` interval. `notify_waiters` is fire-and-
        // forget — sleepers registered AFTER this call do not
        // observe it, but `arm_timer`'s post-lock running check
        // catches that case and never spawns the sleeper in the
        // first place. The two mechanisms together close the race
        // codex flagged on the round-2 review.
        self.shutdown_notify.notify_waiters();
        if let Ok(mut handle) = self.timer_handle.try_lock() {
            if let Some(h) = handle.take() {
                h.abort();
            }
        }
        info!("cron service shutdown signalled");
    }

    /// Add a new cron job.
    pub fn add_job(
        self: &std::sync::Arc<Self>,
        name: String,
        schedule: CronSchedule,
        payload: CronPayload,
    ) -> Result<CronJob> {
        self.add_job_with_tz(name, schedule, payload, None)
    }

    /// Add a new cron job with an optional IANA timezone.
    pub fn add_job_with_tz(
        self: &std::sync::Arc<Self>,
        name: String,
        schedule: CronSchedule,
        payload: CronPayload,
        timezone: Option<String>,
    ) -> Result<CronJob> {
        self.add_job_with_origin(name, schedule, payload, timezone, CronOrigin::default())
    }

    /// Add a job that records what created it.
    ///
    /// The origin is what lets `loop/delete` find this job later. Callers that
    /// have no originating context pass [`CronOrigin::default`] and the field is
    /// omitted from the stored JSON entirely — a hand-made job looks exactly as
    /// it did before this existed.
    pub fn add_job_with_origin(
        self: &std::sync::Arc<Self>,
        name: String,
        schedule: CronSchedule,
        payload: CronPayload,
        timezone: Option<String>,
        origin: CronOrigin,
    ) -> Result<CronJob> {
        let now_ms = Utc::now().timestamp_millis();
        if let CronSchedule::At { at_ms } = schedule {
            eyre::ensure!(
                crate::cron_types::is_supported_cron_run_at_ms(at_ms),
                "invalid At timestamp: expected a representable UTC instant before 2100"
            );
        }
        let id = short_id();

        let delete_after_run = matches!(schedule, CronSchedule::At { .. });

        let mut job = CronJob {
            id: id.clone(),
            name,
            enabled: true,
            schedule,
            payload,
            state: Default::default(),
            created_at_ms: now_ms,
            delete_after_run,
            timezone,
            origin,
        };
        job.compute_first_run(now_ms)?;

        let result = job.clone();

        {
            // Mutate + persist under ONE lock hold (persistence
            // invariant — see persist_store_locked). Roll the push back
            // on a failed write so memory never diverges from the file.
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.jobs.push(job);
            if let Err(error) = persist_store_locked(&self.store_path, &store) {
                store.jobs.retain(|j| j.id != id);
                return Err(error);
            }
        }

        self.arm_timer();

        debug!(id = %id, "added cron job");
        Ok(result)
    }

    /// Remove a cron job by ID. Returns true if found and removed.
    pub fn remove_job(self: &std::sync::Arc<Self>, id: &str) -> bool {
        let removed = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let mut extracted = Vec::new();
            let mut kept = Vec::with_capacity(store.jobs.len());
            for job in store.jobs.drain(..) {
                if job.id == id {
                    extracted.push(job);
                } else {
                    kept.push(job);
                }
            }
            store.jobs = kept;
            if extracted.is_empty() {
                false
            } else if let Err(e) = persist_store_locked(&self.store_path, &store) {
                // Failed write: put the job back so memory matches the
                // file (persistence invariant), and report not-removed.
                store.jobs.extend(extracted);
                tracing::warn!("failed to save cron store: {e}");
                false
            } else {
                true
            }
        };

        if removed {
            self.arm_timer();
            debug!(id = %id, "removed cron job");
        }

        removed
    }

    /// Remove every job created by `loop_id`. Returns the ids removed.
    ///
    /// Called when a loop is deleted. A job whose origin names the loop has
    /// nothing left that wants it: the loop is gone, and before jobs recorded an
    /// origin there was no way to find them at all — they simply kept firing.
    ///
    /// Matches on the recorded origin only, never on `name`. Job names are
    /// derived from message text, so reaping by name would delete a job merely
    /// because a user mentioned the loop in a message.
    ///
    /// Mutate + persist under one lock hold, and roll the whole batch back on a
    /// failed write, so memory never diverges from the file — the same
    /// persistence invariant `remove_job` keeps.
    pub fn remove_jobs_for_loop(self: &std::sync::Arc<Self>, loop_id: &str) -> Vec<String> {
        let removed = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let mut extracted = Vec::new();
            let mut kept = Vec::with_capacity(store.jobs.len());
            for job in store.jobs.drain(..) {
                if job.belongs_to_loop(loop_id) {
                    extracted.push(job);
                } else {
                    kept.push(job);
                }
            }
            store.jobs = kept;
            if extracted.is_empty() {
                Vec::new()
            } else if let Err(e) = persist_store_locked(&self.store_path, &store) {
                store.jobs.extend(extracted);
                tracing::warn!(loop_id = %loop_id, "failed to save cron store: {e}");
                Vec::new()
            } else {
                extracted.into_iter().map(|j| j.id).collect()
            }
        };

        if !removed.is_empty() {
            self.arm_timer();
            debug!(loop_id = %loop_id, count = removed.len(), "reaped cron jobs for deleted loop");
        }

        removed
    }

    /// List all enabled jobs, sorted by next run time.
    pub fn list_jobs(&self) -> Vec<CronJob> {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs: Vec<_> = store.jobs.iter().filter(|j| j.enabled).cloned().collect();
        jobs.sort_by_key(|j| j.state.next_run_at_ms.unwrap_or(i64::MAX));
        jobs
    }

    /// List all jobs (including disabled), sorted by next run time.
    pub fn list_all_jobs(&self) -> Vec<CronJob> {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut jobs: Vec<_> = store.jobs.clone();
        jobs.sort_by_key(|j| j.state.next_run_at_ms.unwrap_or(i64::MAX));
        jobs
    }

    /// Enable or disable a cron job. Returns true if found.
    pub fn enable_job(self: &std::sync::Arc<Self>, id: &str, enabled: bool) -> bool {
        let found = {
            let now_ms = Utc::now().timestamp_millis();
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) {
                let prior = job.clone();
                job.enabled = enabled;
                if enabled {
                    job.compute_next_run(now_ms);
                } else {
                    job.state.next_run_at_ms = None;
                }
                if let Err(e) = persist_store_locked(&self.store_path, &store) {
                    // Failed write: revert so memory matches the file.
                    if let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) {
                        *job = prior;
                    }
                    tracing::warn!("failed to save cron store: {e}");
                    false
                } else {
                    true
                }
            } else {
                false
            }
        };

        if found {
            self.arm_timer();
            debug!(id = %id, enabled = %enabled, "toggled cron job");
        }

        found
    }

    /// Enable/disable a job with RECONCILIATION + durable persistence:
    /// under one store-lock hold, re-read `cron.json` into memory
    /// (adopting writes from other owners — a gateway child that ran
    /// and exited, CLI edits), apply the toggle with `enable_job`'s
    /// next-run semantics, and persist — propagating save failures
    /// instead of logging them away.
    ///
    /// This exists for the serve-side `/api/my/cron` toggle: the
    /// long-lived ProfileRuntime service's in-memory store can be
    /// arbitrarily stale w.r.t. the file, and blindly persisting the
    /// stale store would erase other owners' jobs (codex #1612 r2).
    /// `Ok(None)` = job not found; `Err` = persistence failed (the
    /// in-memory store keeps the reloaded + toggled state either way —
    /// strictly fresher than what it held before).
    pub fn toggle_job_reconciling(
        self: &std::sync::Arc<Self>,
        id: &str,
        enabled: bool,
    ) -> Result<Option<CronJob>> {
        let found = {
            let now_ms = Utc::now().timestamp_millis();
            // Reload + toggle + persist under ONE lock hold. Every other
            // mutation persists before releasing this lock (persistence
            // invariant — see persist_store_locked), so the file we
            // reload is never behind unflushed memory, and nothing can
            // interleave between our reload and our write (codex #1612
            // r3 — both P1s).
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(fresh) = load_store(&self.store_path) {
                *store = fresh;
            }
            let prior = store.jobs.clone();
            let found = if let Some(job) = store.jobs.iter_mut().find(|j| j.id == id) {
                job.enabled = enabled;
                if enabled {
                    job.compute_next_run(now_ms);
                } else {
                    job.state.next_run_at_ms = None;
                }
                Some(job.clone())
            } else {
                None
            };
            if found.is_some()
                && let Err(error) = persist_store_locked(&self.store_path, &store)
            {
                // Failed write: revert so memory matches the file.
                store.jobs = prior;
                return Err(error);
            }
            found
        };

        if found.is_some() {
            self.arm_timer();
        }
        Ok(found)
    }

    /// Arm a timer for the earliest due job.
    fn arm_timer(self: &std::sync::Arc<Self>) {
        if !self.running.load(Ordering::Relaxed) {
            return;
        }

        let earliest_ms = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            // A reconciling toggle may have loaded other, invalid persisted jobs.
            let mut invalid = false;
            for job in &mut store.jobs {
                invalid |= job.disable_invalid_timestamps();
            }
            if invalid && let Err(error) = persist_store_locked(&self.store_path, &store) {
                warn!(%error, "failed to persist invalid cron timestamps; restart will retry quarantine");
            }
            store
                .jobs
                .iter()
                .filter(|j| j.enabled)
                .filter_map(|j| j.state.next_run_at_ms)
                .min()
        };

        let Some(target_ms) = earliest_ms else {
            return;
        };

        let now_ms = Utc::now().timestamp_millis();
        let delay_ms = target_ms.saturating_sub(now_ms).max(0) as u64;

        let this = std::sync::Arc::clone(self);

        // Cancel existing timer
        let this2 = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let mut handle = this2.timer_handle.lock().await;
            if let Some(h) = handle.take() {
                h.abort();
            }

            // Re-check `running` AFTER acquiring the lock so a
            // concurrent `shutdown_signal` (which flips `running` to
            // false synchronously) is observed deterministically.
            // Without this re-check, the following race window leaks
            // the timer task past shutdown:
            //   T1: shutdown_signal sets running=false, try_lock fails
            //       (this task already holds the lock).
            //   T1: shutdown_signal returns; Drop completes.
            //   T2: this task spawns a new sleeper, stores the handle,
            //       drops the lock — the sleeper now self-holds an
            //       Arc<CronService> for `delay_ms`, blocking the
            //       service from deallocating.
            // With the re-check, `running == false` short-circuits and
            // the lock is released without installing a new handle;
            // the sleeper self-Arc release path collapses immediately.
            if !this2.running.load(Ordering::Relaxed) {
                return;
            }

            let new_handle = tokio::spawn(async move {
                // Round-4 codex fix: race-proof sleep via
                // `tokio::select!` against the service's shutdown
                // notify, with the notify waiter registered BEFORE
                // the final running check.
                //
                // `Notify::notified()` returns a future; the future
                // only registers as a waiter on first poll. Tokio
                // documents that any `notify_waiters()` call that
                // happens after `notified()` has been polled at least
                // once will wake the waiter — but a `notify_waiters`
                // that fires before the first poll is *missed*.
                //
                // To close the window where `shutdown_signal` fires
                // after the post-lock running check (above) but
                // before this sleeper subscribes to the notify, we:
                //   1. Construct the `notified()` future first.
                //   2. Pin it and poll it once via `Future::poll`
                //      indirectly by entering the `select!` block —
                //      `tokio::select!` polls all branches on first
                //      entry, which registers the notify waiter
                //      atomically.
                //   3. Inside the sleep arm, re-check `running`
                //      after the sleep wins so a missed-notify edge
                //      case still short-circuits `on_timer()`.
                //   4. Pre-`select!`, check `running` one more time
                //      so the case where `shutdown_signal` fired
                //      between the parent's `running` check and this
                //      task starting also terminates promptly.
                //
                // Combined: either (a) `running == false` is observed
                // before `select!` and we exit, or (b) the notify
                // waiter is registered atomically with the sleep
                // start and a subsequent `notify_waiters` wakes it,
                // or (c) the sleep wins, sees `running == false`,
                // and skips `on_timer()`. There is no path where
                // the sleeper self-Arc-pins for `delay_ms` after a
                // shutdown has fired.
                if !this.running.load(Ordering::Relaxed) {
                    return;
                }
                let notified = this.shutdown_notify.notified();
                tokio::pin!(notified);
                // Force the `notified()` future to register its
                // waiter before we re-check `running`. After this
                // call returns, any subsequent `notify_waiters` will
                // wake us.
                notified.as_mut().enable();
                // Re-check running AFTER the waiter is registered.
                // If `shutdown_signal` raced in between the previous
                // load and `enable()`, this check catches it. If it
                // races in AFTER `enable()`, the select arm catches
                // it.
                if !this.running.load(Ordering::Relaxed) {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {
                        if this.running.load(Ordering::Relaxed) {
                            this.on_timer().await;
                        }
                    }
                    _ = &mut notified => {
                        // Shutdown raced in — drop the Arc and exit.
                    }
                }
            });

            *handle = Some(new_handle);
        });
    }

    /// Called when the timer fires: execute due jobs, update state, re-arm.
    async fn on_timer(self: &std::sync::Arc<Self>) {
        if !self.running.load(Ordering::Relaxed) {
            return;
        }

        let now_ms = Utc::now().timestamp_millis();

        // Reserve-then-fire: collect due jobs AND advance their schedule
        // state in ONE synchronous critical section, BEFORE any await.
        //
        // The old fire-then-advance ordering double-fired: while
        // `execute_job` was awaiting the bus send, the store still held
        // the firing job's past-due `next_run_at_ms`. Any concurrent
        // `arm_timer` (add_job / remove_job / enable_job) read that stale
        // value, computed a zero delay, aborted this task mid-fire (so
        // the advance below never ran), and spawned a zero-delay sleeper
        // that re-collected the SAME still-due job and fired it again.
        //
        // Legacy mpsc delivery advances under the same lock that collects,
        // so a concurrent arm_timer sees the post-advance next_run. The
        // acknowledged serve-delivery path deliberately does NOT advance or
        // delete before acceptance: its occurrence remains due until the
        // session queue commits. Safety there comes from serial in-unit
        // execution plus the occurrence dedupe key — an abort before the
        // commit redelivers, and the queue collapses the repeat.
        // The reserve+advance+persist critical section is SYNCHRONOUS
        // (std Mutex + std::fs write) and must stay atomic to keep the
        // persistence invariant (persist under the same lock hold that
        // reserved — codex #1612 r3). Run the WHOLE section on the
        // blocking pool so its fs write never occupies a tokio worker,
        // even on a slow/full/network FS or a one-worker runtime
        // (codex #1612 r4 P1).
        //
        // The reserve→deliver→re-arm chain runs as ONE DETACHED task
        // (codex #1612 r5 P1). This on_timer future runs inside the
        // armed timer task, and EVERY schedule mutation (add_job /
        // remove_job / enable_job) calls arm_timer, which aborts that
        // task. If delivery lived here, an abort landing after the
        // blocking reservation committed but before (or during) the bus
        // sends would swallow the firing: the reservation already
        // advanced+persisted next_run, so the re-armed timer sees a
        // future-dated job and silently skips the occurrence. Detached,
        // an abort only ever cancels the SLEEP between ticks — a tick
        // that has begun always finishes reserve → deliver → re-arm.
        // Overlap is safe by construction: reservation is atomic under
        // the store lock, so a concurrent tick finds nothing due.
        // Shutdown does not leak the unit: execute_job races each send
        // against shutdown_notify, and arm_timer no-ops once `running`
        // is false.
        let this = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let reserve = std::sync::Arc::clone(&this);
            let due_jobs: Vec<CronJob> = tokio::task::spawn_blocking(move || {
                let mut store = reserve.store.lock().unwrap_or_else(|e| e.into_inner());
                let mut due = Vec::new();
                let mut to_delete = Vec::new();

                for stored_job in &mut store.jobs {
                    if !stored_job.is_due(now_ms) {
                        continue;
                    }
                    if reserve.delivery.is_some() {
                        let Some(deadline) = stored_job.state.next_run_at_ms else {
                            continue;
                        };
                        let fire_at = *stored_job.state.delivery_fire_at_ms.get_or_insert(deadline);
                        let occurrence = (stored_job.id.clone(), fire_at);
                        if !reserve
                            .delivery_in_flight
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(occurrence)
                        {
                            continue;
                        }
                    }
                    due.push(stored_job.clone());

                    if reserve.delivery.is_none() {
                        stored_job.state.last_run_at_ms = Some(now_ms);
                        stored_job.state.last_status = Some("ok".into());
                        stored_job.state.last_error = None;

                        if stored_job.delete_after_run {
                            to_delete.push(stored_job.id.clone());
                        } else {
                            stored_job.compute_next_run(now_ms);
                        }
                    }
                }

                store.jobs.retain(|j| !to_delete.contains(&j.id));
                // A failed write is logged and the tick proceeds —
                // next_run stays advanced in memory, so no double-fire;
                // the file catches up on the next successful persist.
                if let Err(e) = persist_store_locked(&reserve.store_path, &store) {
                    tracing::warn!("failed to save cron store: {e}");
                }
                due
            })
            .await
            .unwrap_or_default();

            for job in &due_jobs {
                this.execute_job(job).await;
            }

            this.arm_timer();
        });
    }

    /// Fire a single job by sending an InboundMessage into the bus.
    async fn execute_job(self: &std::sync::Arc<Self>, job: &CronJob) {
        info!(job_id = %job.id, name = %job.name, mode = ?job.payload.mode, "executing cron job");

        // Notify jobs never reach the bus. The bus is what turns a cron fire
        // into an `InboundMessage` the gateway answers with a model turn, so
        // sending one here would spend a turn restating text the job already
        // holds. Returning before the send is the whole saving: a 60s notify job
        // costs 1440 deliveries a day and zero tokens.
        if job.payload.mode == CronMode::Notify {
            debug!(
                job_id = %job.id,
                channel = ?job.payload.channel,
                "cron notify: delivering message verbatim, no model turn"
            );
            if self.delivery.is_some() {
                self.complete_delivery(job).await;
                self.finish_delivery(job);
            }
            return;
        }

        let msg = InboundMessage {
            channel: "system".into(),
            sender_id: "cron".into(),
            chat_id: job.id.clone(),
            content: job.payload.message.clone(),
            timestamp: Utc::now(),
            media: vec![],
            metadata: serde_json::json!({
                "cron_job_id": job.id,
                "deliver_to_channel": job.payload.channel,
                "deliver_to_chat_id": job.payload.chat_id,
            }),
            message_id: None,
            origin: octos_core::MessageOrigin::ExternalUser,
        };

        if let Some(delivery) = self.delivery.clone() {
            let notified = self.shutdown_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.running.load(Ordering::Relaxed) {
                self.record_delivery_failure(job, "delivery_unavailable".to_owned())
                    .await;
                return;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {
                    self.record_delivery_failure(job, "delivery_unavailable".to_owned()).await;
                }
                outcome = delivery.deliver(job) => {
                    match outcome {
                        Ok(()) => self.complete_delivery(job).await,
                        Err(reason) => self.record_delivery_failure(job, reason).await,
                    }
                }
            }
            self.finish_delivery(job);
            return;
        }

        // The delivery unit is detached (not abort-targeted), so a
        // shutdown can no longer cancel an in-flight send by aborting
        // the timer task. Race the send against the shutdown notify —
        // check-then-select, same missed-notify-proof ordering as the
        // sleeper in arm_timer: register the waiter FIRST, then check
        // `running`, so a shutdown that fires before registration is
        // caught by the flag and one that fires after wakes the select.
        // Without this, a full bus channel whose receiver stopped
        // draining at shutdown would park the send forever, pinning the
        // service Arc. Dropping the delivery on shutdown matches the
        // old abort semantics: the reservation stays advanced, so the
        // occurrence is skipped, never double-fired.
        //
        // `biased` with the notify arm FIRST (codex #1612 r6 P2): when
        // shutdown lands between the `running` check and the select's
        // first poll, BOTH arms are ready (the bus may have capacity).
        // An unbiased select! randomizes the winner, so the send could
        // deliver a cron message after the service stopped — the old
        // abort semantics never allowed that. Biased polling makes
        // cancellation take precedence deterministically.
        let notified = self.shutdown_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.running.load(Ordering::Relaxed) {
            warn!(job_id = %job.id, "cron service stopped; dropping cron delivery");
            return;
        }
        tokio::select! {
            biased;
            _ = &mut notified => {
                warn!(job_id = %job.id, "cron service shut down during delivery; dropping cron message");
            }
            res = self.inbound_tx.send(msg) => {
                if let Err(e) = res {
                    warn!(error = %e, job_id = %job.id, "failed to send cron message to bus");
                }
            }
        }
    }

    fn finish_delivery(&self, job: &CronJob) {
        let occurrence = (
            job.id.clone(),
            job.state
                .delivery_fire_at_ms
                .or(job.state.next_run_at_ms)
                .unwrap_or(0),
        );
        self.delivery_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&occurrence);
    }

    async fn complete_delivery(self: &std::sync::Arc<Self>, job: &CronJob) {
        let this = std::sync::Arc::clone(self);
        let job = job.clone();
        let now_ms = Utc::now().timestamp_millis();
        let _ = tokio::task::spawn_blocking(move || {
            let mut store = this.store.lock().unwrap_or_else(|e| e.into_inner());
            if job.delete_after_run {
                store.jobs.retain(|candidate| candidate.id != job.id);
            } else if let Some(stored) = store
                .jobs
                .iter_mut()
                .find(|candidate| candidate.id == job.id)
            {
                stored.state.last_run_at_ms = Some(now_ms);
                stored.state.last_status = Some("ok".into());
                stored.state.last_error = None;
                stored.compute_next_run(now_ms);
            }
            if let Err(error) = persist_store_locked(&this.store_path, &store) {
                warn!(%error, job_id = %job.id, "failed to persist accepted cron delivery");
            }
        })
        .await;
    }

    async fn record_delivery_failure(self: &std::sync::Arc<Self>, job: &CronJob, reason: String) {
        let this = std::sync::Arc::clone(self);
        let mut failed = job.clone();
        let now_ms = Utc::now().timestamp_millis();
        let _ = tokio::task::spawn_blocking(move || {
            failed.state.delivery_attempts = failed.state.delivery_attempts.saturating_add(1);
            let attempts = failed.state.delivery_attempts;
            failed.state.last_error = Some(reason);
            failed.state.last_status = Some(if attempts >= MAX_DELIVERY_ATTEMPTS {
                "disabled".into()
            } else {
                "error".into()
            });
            failed.state.next_run_at_ms =
                (attempts < MAX_DELIVERY_ATTEMPTS).then_some(now_ms + DELIVERY_RETRY_DELAY_MS);
            failed.enabled = attempts < MAX_DELIVERY_ATTEMPTS;
            let mut store = this.store.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(stored) = store
                .jobs
                .iter_mut()
                .find(|candidate| candidate.id == failed.id)
            {
                *stored = failed;
            }
            if let Err(error) = persist_store_locked(&this.store_path, &store) {
                warn!(%error, "failed to persist cron delivery failure");
            }
        })
        .await;
    }
}

/// Serialize + atomically replace `cron.json`. The caller MUST hold the
/// store lock for the whole call — that is the service's persistence
/// invariant (every mutation persists before releasing the lock), which
/// keeps memory and file in lockstep so no writer can interleave a
/// stale snapshot (codex #1612 r3). Unique temp names keep
/// out-of-process writers from colliding on a shared `cron.tmp`.
fn persist_store_locked(store_path: &Path, store: &CronStore) -> Result<()> {
    let json = serde_json::to_string_pretty(store).wrap_err("failed to serialize cron store")?;
    write_cron_json_atomic(store_path, &json)
}

/// Process-global temp-name sequence, shared by EVERY cron writer
/// (`CronService::persist_store_locked` AND the serve-side file toggle
/// in `cron_panel.rs`), so no two writers can pick the same
/// `cron.tmp-<pid>-<seq>` path and consume each other's temp file
/// (codex #1612 r4 P2).
static CRON_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Serialize-free atomic replace of `cron.json`: write to a unique temp
/// then rename. The ONLY cron writer primitive — every mutation path
/// and the serve-side file toggle route through it (shared temp
/// sequence, consistent cleanup). Partial temp files are removed on
/// BOTH the write and rename error paths so repeated failures cannot
/// accumulate orphans (codex #1612 r4 P2).
pub fn write_cron_json_atomic(store_path: &Path, json: &str) -> Result<()> {
    let tmp_path = store_path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        CRON_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // #2005 — fsync the temp file BEFORE the rename, and the directory AFTER.
    // The rename was already atomic, but not DURABLE: a hard power loss could
    // leave a zero-length / truncated `cron.json`, which is exactly the input
    // that used to make the service start with no jobs and then overwrite the
    // real ones. Mirrors the pattern already used by
    // `octos-cli::autonomy::supervisor_store` and `octos-memory::memory_store`.
    if let Err(error) = write_and_sync(&tmp_path, json) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error.wrap_err("failed to write cron store temp"));
    }
    if let Err(error) = std::fs::rename(&tmp_path, store_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(eyre::Report::new(error).wrap_err("failed to rename cron store"));
    }
    if let Some(dir) = store_path.parent() {
        fsync_dir(dir);
    }
    Ok(())
}

/// Write `json` to `path` and fsync the FILE before it is renamed into place.
fn write_and_sync(path: &Path, json: &str) -> Result<()> {
    use std::io::Write as _;
    let mut file = std::fs::File::create(path)?;
    file.write_all(json.as_bytes())?;
    // `flush()` on a std File is a no-op (no userspace buffer) — `sync_all` is
    // what actually gets the bytes to stable storage.
    file.sync_all()?;
    Ok(())
}

/// fsync a directory so a rename into it is durable. Best-effort: on non-Unix
/// std cannot open a directory for syncing, so the rename there is only as
/// durable as the filesystem makes it (it stays atomic either way).
fn fsync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(handle) = std::fs::File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

fn load_store(path: &Path) -> Option<CronStore> {
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

/// #2005 — load the cron store, QUARANTINING a corrupt file instead of
/// silently starting with zero jobs.
///
/// The old path was `load_store(..).unwrap_or_default()`, which collapsed
/// "file absent" (legitimate first run) and "file present but unreadable /
/// unparseable" into the same empty store — with no error and no log line.
/// That is silent total loss, because the store is not read-only: the next
/// `add_job` / `enable_job` persists the empty-plus-one store OVER the real
/// `cron.json`, destroying every other job permanently.
///
/// Absent stays silent (first run is normal). Corrupt is loud AND preserved:
/// the bytes are renamed aside so a later persist cannot overwrite them, and
/// the operator can recover the jobs by hand. We still return an empty store
/// so the service starts — cron being down is bad, but it is recoverable;
/// losing the definitions is not.
fn load_store_or_quarantine(path: &Path) -> CronStore {
    let data = match std::fs::read_to_string(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // First run: no file yet. Legitimate, stay quiet.
            return CronStore::default();
        }
        Err(error) => {
            tracing::error!(
                path = %path.display(),
                %error,
                "cron store is unreadable; quarantining it and starting with NO jobs. \
                 Existing schedules will not fire until this is resolved.",
            );
            quarantine_cron_store(path);
            return CronStore::default();
        }
    };
    match serde_json::from_str(&data) {
        Ok(store) => store,
        Err(error) => {
            tracing::error!(
                path = %path.display(),
                %error,
                bytes = data.len(),
                "cron store is corrupt; quarantining it and starting with NO jobs. \
                 Existing schedules will not fire until this is resolved.",
            );
            quarantine_cron_store(path);
            CronStore::default()
        }
    }
}

/// Move a corrupt cron store aside so the next persist cannot overwrite it.
/// Best-effort: if the rename fails we have still logged the corruption, and
/// leaving the file in place is no worse than the pre-#2005 behaviour.
fn quarantine_cron_store(path: &Path) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let quarantined = path.with_extension(format!("corrupt-{stamp}"));
    match std::fs::rename(path, &quarantined) {
        Ok(()) => tracing::error!(
            quarantined = %quarantined.display(),
            "corrupt cron store preserved here — recover job definitions from it",
        ),
        Err(error) => tracing::error!(
            path = %path.display(),
            %error,
            "could not quarantine the corrupt cron store",
        ),
    }
}

/// Generate a short 8-char hex ID.
///
/// Derived from the RANDOM low bits of a v7 UUID (the `rand_b` field), not the
/// timestamp prefix. The previous `format!("{:x}", …)[..8]` (a) dropped a
/// leading-zero nibble because `{:x}` omits leading zeros, shifting the window,
/// and (b) sliced the HIGH hex chars — the 48-bit millisecond timestamp — so it
/// carried ZERO random bits and every job created within the same time window
/// shared an id. Zero-pad to a full 32 hex chars and take the LOW 8 (the low
/// 32 bits fall entirely inside v7's 62-bit random field).
fn short_id() -> String {
    let id = uuid::Uuid::now_v7();
    let hex = format!("{:032x}", id.as_u128());
    hex[hex.len() - 8..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(message: &str, mode: CronMode) -> CronPayload {
        CronPayload {
            message: message.into(),
            deliver: false,
            channel: None,
            chat_id: None,
            mode,
        }
    }

    fn every_minute() -> CronSchedule {
        CronSchedule::Every { every_ms: 60_000 }
    }

    #[tokio::test]
    async fn should_isolate_invalid_timestamps_and_recover_repaired_jobs() {
        // A wrapped deadline or invalid At must neither panic nor starve the
        // real 500ms neighbour, and saturating to zero must not execute bad work.
        // The window is generous: bad rows fire immediately and panic; a truly
        // starved neighbour is still caught by the timeout. CI runners under
        // load repeatedly missed 2.5s for three 500ms ticks (T-0870).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cron.json");
        let (tx, mut rx) = mpsc::channel(32);
        let seed = std::sync::Arc::new(CronService::new(&path, tx.clone()));
        let normal = seed
            .add_job(
                "normal".into(),
                CronSchedule::Every { every_ms: 500 },
                payload("normal", Default::default()),
            )
            .unwrap();
        let now = Utc::now().timestamp_millis();
        let mut jobs = vec![normal.clone()];
        for (id, schedule, next) in [
            ("wrapped", every_minute(), Some(now.wrapping_add(i64::MAX))),
            ("at-min", CronSchedule::At { at_ms: i64::MIN }, None),
            ("at-cached", CronSchedule::At { at_ms: i64::MIN }, Some(now)),
            (
                "at-max",
                CronSchedule::At { at_ms: i64::MAX },
                Some(i64::MAX),
            ),
            (
                "overdue",
                CronSchedule::At { at_ms: now - 1000 },
                Some(now - 1000),
            ),
        ] {
            let mut job = normal.clone();
            job.id = id.into();
            job.payload.message = id.into();
            job.schedule = schedule;
            job.state.next_run_at_ms = next;
            jobs.push(job);
        }
        persist_store_locked(&path, &CronStore { version: 1, jobs }).unwrap();
        drop(seed);
        let service = std::sync::Arc::new(CronService::new(&path, tx.clone()));
        service.start();
        let observed = tokio::time::timeout(std::time::Duration::from_millis(10_000), async {
            let (mut normal_fires, mut overdue_fires) = (0, 0);
            while normal_fires < 3 || overdue_fires < 1 {
                match rx.recv().await.unwrap().content.as_str() {
                    "normal" => normal_fires += 1,
                    "overdue" => overdue_fires += 1,
                    other => panic!("invalid job fired: {other}"),
                }
                assert!(overdue_fires <= 1);
            }
        })
        .await;
        observed.expect("invalid persisted timestamp starved the healthy 500ms job");
        // A live reconciliation also isolates invalid rows loaded from disk.
        let mut imported: CronStore =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut bad = normal.clone();
        bad.id = "reloaded".into();
        bad.state.next_run_at_ms = Some(i64::MIN);
        imported.jobs.push(bad);
        persist_store_locked(&path, &imported).unwrap();
        service
            .toggle_job_reconciling(&normal.id, true)
            .unwrap()
            .unwrap();
        service.stop().await;
        let mut stored: CronStore = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for id in ["wrapped", "at-min", "at-cached", "at-max", "reloaded"] {
            let job = stored
                .jobs
                .iter()
                .find(|job| job.id == id)
                .expect("invalid job retained for repair");
            assert!(!job.enabled, "{}", job.id);
            assert_eq!(job.state.next_run_at_ms, None);
            assert_eq!(job.state.last_status.as_deref(), Some("error"));
            assert!(
                job.state
                    .last_error
                    .as_deref()
                    .unwrap()
                    .contains("timestamp")
            );
        }
        // Repair the schedule on disk, then reconcile+enable in the same service.
        let repaired = stored.jobs.iter_mut().find(|j| j.id == "at-min").unwrap();
        repaired.schedule = CronSchedule::At {
            at_ms: Utc::now().timestamp_millis() + 50,
        };
        persist_store_locked(&path, &stored).unwrap();
        assert!(
            service
                .toggle_job_reconciling("at-min", true)
                .unwrap()
                .unwrap()
                .enabled
        );
        drop(service);
        // Restart proves quarantine was durable and repaired work can execute.
        let restarted = std::sync::Arc::new(CronService::new(&path, tx));
        restarted.start();
        let recovered = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let msg = rx.recv().await.unwrap();
                if msg.content == "at-min" {
                    break;
                }
                assert_eq!(msg.content, "normal");
            }
        })
        .await;
        restarted.stop().await;
        recovered.expect("repaired At job did not resume");
        let recovered_job = restarted
            .list_all_jobs()
            .into_iter()
            .find(|j| j.id == "at-min")
            .unwrap();
        assert_eq!(recovered_job.state.last_status.as_deref(), Some("ok"));
        assert_eq!(recovered_job.state.last_error, None);
    }

    #[test]
    fn should_reject_invalid_at_before_persisting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cron.json");
        let (tx, _rx) = mpsc::channel(1);
        let service = std::sync::Arc::new(CronService::new(&path, tx));
        for at_ms in [i64::MIN, i64::MAX] {
            assert!(
                service
                    .add_job(
                        "bad".into(),
                        CronSchedule::At { at_ms },
                        payload("bad", Default::default())
                    )
                    .is_err()
            );
            assert!(!path.exists());
            assert!(service.list_all_jobs().is_empty());
        }
    }

    #[test]
    fn creation_rejects_unschedulable_cron_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cron.json");
        let (tx, _rx) = mpsc::channel(1);
        let service = std::sync::Arc::new(CronService::new(&path, tx));
        for existing in [false, true] {
            if existing {
                service
                    .add_job(
                        "legacy".into(),
                        CronSchedule::Cron {
                            expr: "0 0 9 * * 1 *".into(),
                        },
                        payload("keep Sunday numbering", Default::default()),
                    )
                    .unwrap();
            }
            let before = std::fs::read(&path).ok();
            let count = service.list_all_jobs().len();
            for expr in [
                "nope",
                "0 0 0 31 2 * *",
                "0 0 0 1 1 * 2000",
                "0 0 0 1 1 * 2100",
            ] {
                assert!(
                    service
                        .add_job(
                            "bad".into(),
                            CronSchedule::Cron { expr: expr.into() },
                            payload("bad", Default::default())
                        )
                        .is_err(),
                    "accepted {expr}"
                );
                assert_eq!(std::fs::read(&path).ok(), before);
                assert_eq!(service.list_all_jobs().len(), count);
            }
        }
    }

    #[test]
    fn concurrent_adds_and_reconciling_toggles_lose_nothing() {
        // codex #1612 r3: every mutation persists before releasing the
        // store lock, so a reload-based reconcile can never revert an
        // unflushed add, and no writer can interleave a stale snapshot
        // between another's serialize and rename. 8 adds racing 8
        // reconciling toggles must land ALL adds in the file.
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(64);
        let service = std::sync::Arc::new(CronService::new(dir.path().join("cron.json"), tx));
        let seeded = service
            .add_job(
                "seed".into(),
                every_minute(),
                payload("m", Default::default()),
            )
            .unwrap();

        let mut handles = Vec::new();
        for i in 0..8 {
            let svc = std::sync::Arc::clone(&service);
            handles.push(std::thread::spawn(move || {
                svc.add_job(
                    format!("racer-{i}"),
                    every_minute(),
                    payload("m", Default::default()),
                )
                .unwrap();
            }));
            let svc = std::sync::Arc::clone(&service);
            let seed_id = seeded.id.clone();
            handles.push(std::thread::spawn(move || {
                svc.toggle_job_reconciling(&seed_id, i % 2 == 0)
                    .unwrap()
                    .expect("seed job present");
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let file: CronStore =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("cron.json")).unwrap())
                .unwrap();
        assert_eq!(
            file.jobs.len(),
            9,
            "all 8 racing adds + the seed must survive: {:?}",
            file.jobs.iter().map(|j| j.name.clone()).collect::<Vec<_>>()
        );
        // And memory agrees with the file (persistence invariant).
        assert_eq!(service.list_all_jobs().len(), 9);
    }

    /// Poll `cond` until true or panic after 5s. Condition-polling (not a
    /// blind sleep): under-waiting is impossible, over-waiting is bounded.
    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for: {what}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    /// Capture the armed timer task, let a routine `add_job` re-arm (and so
    /// abort) it, and wait until the abort has provably landed.
    async fn rearm_and_wait_for_abort(service: &std::sync::Arc<CronService>) {
        let timer_abort = {
            let guard = service.timer_handle.lock().await;
            let armed = guard.as_ref().expect("timer task must be armed");
            armed.abort_handle()
        };
        let every = CronSchedule::Every { every_ms: 600_000 };
        let job = payload("unrelated", Default::default());
        service.add_job("unrelated".into(), every, job).unwrap();
        wait_until("timer task aborted by the re-arm", || {
            timer_abort.is_finished()
        })
        .await;
    }

    /// Regression: re-arming the timer while a job is mid-fire must not
    /// fire that job a second time.
    ///
    /// Forcing the window deterministically: the bus channel has capacity
    /// 1 and two jobs are due. `on_timer` collects both, `send(J1)`
    /// succeeds (fire #1, fills the channel), `send(J2)` parks — holding
    /// `on_timer` open BEFORE it advances `next_run_at_ms` (the buggy
    /// fire-then-advance ordering). J1's stored `next_run_at_ms` is still
    /// past-due, pinned for as long as the test leaves the channel full.
    /// A concurrent `add_job` then runs `arm_timer`, which reads that
    /// stale past-due value, computes delay 0, aborts the parked timer
    /// task (killing it before the advance ever happens), and spawns a
    /// zero-delay sleeper that re-collects the still-due J1 and fires it
    /// AGAIN. The test only starts draining after the original timer
    /// task is provably dead (`AbortHandle::is_finished`), so the
    /// interleaving is fixed, not timing-dependent.
    #[tokio::test]
    async fn should_fire_due_job_exactly_once_when_rearm_races_mid_fire() {
        let dir = tempfile::tempdir().unwrap();
        // Capacity 1: first send succeeds, second send blocks.
        let (tx, mut rx) = mpsc::channel::<InboundMessage>(1);
        let service =
            std::sync::Arc::new(CronService::new(dir.path().join("cron.json"), tx.clone()));

        let payload = |msg: &str| payload(msg, Default::default());

        // Added while stopped, so arm_timer no-ops until start().
        let j1 = service
            .add_job("first".into(), every_minute(), payload("a"))
            .unwrap();
        let j2 = service
            .add_job("second".into(), every_minute(), payload("b"))
            .unwrap();

        // Backdate both jobs (as if their interval elapsed) so they are
        // due the moment the service starts.
        let past_ms = Utc::now().timestamp_millis() - 60_000;
        {
            let mut store = service.store.lock().unwrap();
            for job in store.jobs.iter_mut() {
                job.state.next_run_at_ms = Some(past_ms);
            }
        }

        service.start();

        // J1's fire is in the channel (capacity 1 -> 0) and the timer
        // task is parked on J2's send, mid-fire.
        wait_until("first fire enqueued and timer parked mid-fire", || {
            tx.capacity() == 0
        })
        .await;

        // Concurrent schedule mutation mid-fire; only drain once the original
        // timer task is dead, so it can never resume and advance next_run
        // itself: the double-fire ordering is forced, not raced.
        rearm_and_wait_for_abort(&service).await;

        // Drain: first message must already be there; then collect until
        // the bus goes quiet for 500ms.
        let mut msgs = Vec::new();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("first fire must arrive")
            .expect("bus channel closed unexpectedly");
        msgs.push(first);
        while let Ok(Some(msg)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await
        {
            msgs.push(msg);
        }

        let j1_fires = msgs.iter().filter(|m| m.chat_id == j1.id).count();
        assert_eq!(
            j1_fires,
            1,
            "job {} must fire exactly once across a concurrent re-arm, got {} fires \
             (fired messages: {:?})",
            j1.id,
            j1_fires,
            msgs.iter().map(|m| m.chat_id.clone()).collect::<Vec<_>>()
        );

        // Requirement (2): the fired jobs' next occurrence is scheduled
        // (advanced past the stale backdated value), not perpetually due.
        let jobs = service.list_jobs();
        for id in [&j1.id, &j2.id] {
            let next = jobs
                .iter()
                .find(|j| &j.id == id)
                .expect("job must still exist")
                .state
                .next_run_at_ms;
            assert!(
                next.is_some_and(|t| t > past_ms),
                "job {id} must have its next occurrence scheduled, got {next:?}"
            );
        }

        service.stop().await;
    }

    /// codex #1612 r5 P1: a routine schedule mutation must never swallow
    /// a firing whose reservation already committed.
    ///
    /// The tick is reserve-then-fire: the blocking critical section
    /// advances `next_run_at_ms` and persists, and only then does the
    /// task deliver to the bus. Every mutation (`add_job` / `remove_job`
    /// / `enable_job`) calls `arm_timer`, which ABORTS the armed timer
    /// task. If delivery lives in that abortable future, an abort
    /// landing after the reservation committed but before (or during)
    /// the bus send kills the delivery — and the re-armed timer sees
    /// the advanced next_run and silently skips the occurrence.
    ///
    /// Deterministic interleaving: the bus channel (capacity 1) is
    /// PRE-FILLED, so the tick's send is guaranteed parked (or not yet
    /// polled) — it cannot complete before the test drains. We wait for
    /// the reservation to commit (next_run advanced), let a concurrent
    /// `add_job` abort the timer task, PROVE the task is dead, and only
    /// then drain: the reserved fire must still arrive, because the
    /// reserve→deliver→re-arm unit is detached and no abort can sever
    /// a committed reservation from its delivery.
    #[tokio::test]
    async fn should_deliver_reserved_fire_when_rearm_aborts_timer_mid_tick() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel::<InboundMessage>(1);
        let service =
            std::sync::Arc::new(CronService::new(dir.path().join("cron.json"), tx.clone()));

        let payload = |msg: &str| payload(msg, Default::default());

        // Fill the channel BEFORE the timer can fire: the tick's send
        // parks until the test drains.
        tx.try_send(InboundMessage {
            channel: "system".into(),
            sender_id: "test".into(),
            chat_id: "plug".into(),
            content: "plug".into(),
            timestamp: Utc::now(),
            media: vec![],
            metadata: serde_json::Value::Null,
            message_id: None,
            origin: octos_core::MessageOrigin::ExternalUser,
        })
        .expect("pre-fill send must succeed on an empty capacity-1 channel");

        // Added while stopped, then backdated so it is due immediately.
        let job = service
            .add_job("reserved".into(), every_minute(), payload("reserved fire"))
            .unwrap();
        let past_ms = Utc::now().timestamp_millis() - 60_000;
        {
            let mut store = service.store.lock().unwrap();
            store.jobs[0].state.next_run_at_ms = Some(past_ms);
        }

        service.start();

        // The reservation has committed once next_run is advanced past
        // the backdated value; delivery is parked on the full channel.
        wait_until("reservation committed (next_run advanced)", || {
            service
                .list_jobs()
                .first()
                .and_then(|j| j.state.next_run_at_ms)
                .is_some_and(|t| t > past_ms)
        })
        .await;

        // A routine mutation re-arms (and so aborts) the timer task; only
        // drain once the abort has provably landed, so delivery cannot win
        // by racing ahead of the abort.
        rearm_and_wait_for_abort(&service).await;

        // Drain the plug, then the reserved fire MUST arrive.
        let plug = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("plug message must be readable")
            .expect("bus channel closed unexpectedly");
        assert_eq!(plug.content, "plug");

        let fired = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect(
                "reserved fire must be delivered even though a schedule mutation \
                 aborted the timer task after the reservation committed",
            )
            .expect("bus channel closed unexpectedly");
        assert_eq!(fired.chat_id, job.id);
        assert_eq!(fired.content, "reserved fire");

        service.stop().await;
    }

    /// #2005 — a corrupt `cron.json` must NEVER be silently swallowed into an
    /// empty store that the next mutation then overwrites.
    ///
    /// Old behaviour: `load_store(..).unwrap_or_default()` turned a truncated
    /// file into an empty store with no error and no log line; the next
    /// `add_job` persisted over `cron.json` and every other job was gone for
    /// good. The load-side property that prevents that is: the original bytes
    /// must still exist on disk afterwards.
    #[test]
    fn corrupt_cron_store_is_quarantined_not_silently_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cron.json");
        // A truncated store — exactly what an unfsynced write + power loss
        // leaves behind.
        // Truncated mid-token, as an unfsynced write + power loss leaves it.
        // The cut-off word is deliberately NOT a prefix of a real English word:
        // the `typos` CI gate reads a truncated word as a misspelling and fails
        // the build, which is ironic for a fixture whose whole job is to BE
        // truncated — but not a battle worth having with a spell-checker.
        let corrupt = r#"{"jobs":[{"id":"job-1","name":"nightly zzq"#;
        std::fs::write(&path, corrupt).unwrap();

        let store = load_store_or_quarantine(&path);
        assert!(
            store.jobs.is_empty(),
            "the service still starts (cron down is recoverable; losing the definitions is not)",
        );

        // THE load-bearing assertion: the operator can still get the jobs back.
        let preserved: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("corrupt-"))
            })
            .collect();
        assert_eq!(
            preserved.len(),
            1,
            "the corrupt store must be quarantined aside, not discarded (got {preserved:?})",
        );
        assert_eq!(
            std::fs::read_to_string(&preserved[0]).unwrap(),
            corrupt,
            "the quarantined copy must be byte-identical so jobs can be recovered",
        );
        assert!(
            !path.exists(),
            "the corrupt file is moved aside, so a later persist cannot overwrite it in place",
        );
    }

    /// A MISSING store is the normal first run — it must stay silent and must
    /// NOT create a quarantine file.
    #[derive(Clone)]
    struct TestDelivery {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl CronDelivery for TestDelivery {
        async fn deliver(&self, _job: &CronJob) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail {
                Err("session_not_found".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn delivery_service(
        dir: &std::path::Path,
        fail: bool,
    ) -> (
        std::sync::Arc<CronService>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let service = std::sync::Arc::new(CronService::new_with_delivery(
            dir.join("cron.json"),
            std::sync::Arc::new(TestDelivery {
                calls: calls.clone(),
                fail,
            }),
        ));
        (service, calls)
    }

    /// Delivery runs in a detached task and persistence follows it. Waiting
    /// for the durable state avoids assuming a fixed scheduler/filesystem
    /// latency (25 ms was too short on Windows runners).
    async fn wait_for_store(path: &std::path::Path, expected: impl Fn(&CronStore) -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(store) = load_store(path)
                    && expected(&store)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for cron store state");
    }

    #[tokio::test]
    async fn serve_delivery_deletes_one_shot_only_after_ack() {
        let dir = tempfile::tempdir().unwrap();
        let (service, calls) = delivery_service(dir.path(), false);
        service
            .add_job_with_origin(
                "once".into(),
                CronSchedule::At { at_ms: 0 },
                payload("deliver", CronMode::Agent),
                None,
                CronOrigin::default(),
            )
            .unwrap();
        service.running.store(true, Ordering::Relaxed);
        service.on_timer().await;
        wait_for_store(&dir.path().join("cron.json"), |store| store.jobs.is_empty()).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(
            load_store(&dir.path().join("cron.json"))
                .unwrap()
                .jobs
                .is_empty()
        );
        service.on_timer().await;
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "accepted occurrence never refires"
        );
    }

    #[tokio::test]
    async fn serve_delivery_failure_retains_then_disables_after_five_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let (service, calls) = delivery_service(dir.path(), true);
        service
            .add_job_with_origin(
                "retry".into(),
                CronSchedule::At { at_ms: 0 },
                payload("deliver", CronMode::Agent),
                None,
                CronOrigin::default(),
            )
            .unwrap();
        service.running.store(true, Ordering::Relaxed);
        service.on_timer().await;
        wait_for_store(&dir.path().join("cron.json"), |store| {
            store.jobs.len() == 1 && store.jobs[0].state.delivery_attempts == 1
        })
        .await;
        let first = load_store(&dir.path().join("cron.json")).unwrap();
        assert_eq!(first.jobs.len(), 1);
        assert_eq!(first.jobs[0].state.delivery_attempts, 1);
        assert_eq!(first.jobs[0].state.last_status.as_deref(), Some("error"));
        assert_eq!(
            first.jobs[0].state.last_error.as_deref(),
            Some("session_not_found")
        );
        assert!(first.jobs[0].enabled);
        assert!(first.jobs[0].state.next_run_at_ms.is_some());
        assert_eq!(first.jobs[0].state.delivery_fire_at_ms, Some(0));
        assert!(first.jobs[0].state.last_run_at_ms.is_none());

        for attempt in 2..=5 {
            {
                let mut store = service.store.lock().unwrap();
                // Make the retry due without making its deadline equal to the original fire.
                store.jobs[0].state.next_run_at_ms = Some(i64::from(attempt));
            }
            service.on_timer().await;
            wait_for_store(&dir.path().join("cron.json"), |store| {
                store.jobs.len() == 1 && store.jobs[0].state.delivery_attempts == attempt
            })
            .await;
        }
        let last = load_store(&dir.path().join("cron.json")).unwrap();
        assert_eq!(
            last.jobs.len(),
            1,
            "failed job is retained, never silently deleted"
        );
        assert_eq!(last.jobs[0].state.delivery_attempts, 5);
        assert_eq!(last.jobs[0].state.last_status.as_deref(), Some("disabled"));
        assert_eq!(
            last.jobs[0].state.last_error.as_deref(),
            Some("session_not_found")
        );
        assert_eq!(last.jobs[0].state.delivery_fire_at_ms, Some(0));
        assert!(!last.jobs[0].enabled);
        assert!(last.jobs[0].state.next_run_at_ms.is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 5);
    }
}

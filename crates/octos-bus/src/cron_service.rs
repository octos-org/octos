//! Cron service that fires scheduled jobs into the message bus.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use eyre::{Result, WrapErr};
use octos_core::{InboundMessage, OutboundMessage};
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

    /// Whether this delivery adapter can deliver `CronMode::Notify` jobs
    /// verbatim without triggering an LLM turn.
    fn supports_notify(&self) -> bool {
        false
    }

    /// Deliver a `CronMode::Notify` job verbatim without invoking a model turn.
    async fn deliver_notify(&self, _job: &CronJob) -> Result<(), String> {
        Err("notify_delivery_unsupported".to_owned())
    }
}

const MAX_DELIVERY_ATTEMPTS: u32 = 5;
const DELIVERY_RETRY_DELAY_MS: i64 = 15 * 60 * 1000;

/// Service that manages and executes cron jobs.
pub struct CronService {
    store_path: PathBuf,
    store: Mutex<CronStore>,
    inbound_tx: mpsc::Sender<InboundMessage>,
    outbound_tx: Option<mpsc::Sender<OutboundMessage>>,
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
            outbound_tx: None,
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

    /// Attach an outbound message sink for verbatim `CronMode::Notify` delivery
    /// without invoking an LLM turn.
    pub fn with_outbound(mut self, outbound_tx: mpsc::Sender<OutboundMessage>) -> Self {
        self.outbound_tx = Some(outbound_tx);
        self
    }

    /// Whether this cron service can deliver `CronMode::Notify` jobs verbatim.
    pub fn supports_notify_delivery(&self) -> bool {
        self.outbound_tx.is_some()
            || self
                .delivery
                .as_ref()
                .is_some_and(|delivery| delivery.supports_notify())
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
            let in_flight = self
                .delivery_in_flight
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            store
                .jobs
                .iter()
                .filter(|j| j.enabled)
                .filter(|j| {
                    let occurrence = (j.id.clone(), j.state.next_run_at_ms.unwrap_or(0));
                    !in_flight.contains(&occurrence)
                })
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

                for stored_job in &mut store.jobs {
                    if !stored_job.is_due(now_ms) {
                        continue;
                    }
                    let occurrence = (
                        stored_job.id.clone(),
                        stored_job.state.next_run_at_ms.unwrap_or(0),
                    );
                    if !reserve
                        .delivery_in_flight
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(occurrence)
                    {
                        continue;
                    }
                    // Defer advancing `next_run_at_ms` and deleting
                    // `delete_after_run` one-shot jobs until delivery/send
                    // succeeds, so crashes or send errors never lose a fire.
                    stored_job.state.delivery_fire_at_ms = stored_job.state.next_run_at_ms;
                    due.push(stored_job.clone());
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

    /// Fire a single job, committing schedule advancement or one-shot deletion
    /// only after delivery succeeds, and always releasing the in-flight slot.
    async fn execute_job(self: &std::sync::Arc<Self>, job: &CronJob) {
        self.execute_job_inner(job).await;
        self.finish_delivery(job);
    }

    async fn execute_job_inner(self: &std::sync::Arc<Self>, job: &CronJob) {
        info!(job_id = %job.id, name = %job.name, mode = ?job.payload.mode, "executing cron job");

        // Notify jobs never enter the inbound agent bus: they deliver
        // `job.payload.message` verbatim to the outbound channel sink (or a
        // notify-capable `CronDelivery`), costing zero LLM tokens.
        if job.payload.mode == CronMode::Notify {
            if let Some(outbound_tx) = self.outbound_tx.clone() {
                let channel = job
                    .payload
                    .channel
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let chat_id = job
                    .payload
                    .chat_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let (Some(channel), Some(chat_id)) = (channel, chat_id) else {
                    warn!(
                        job_id = %job.id,
                        channel = ?job.payload.channel,
                        chat_id = ?job.payload.chat_id,
                        "cron notify job missing channel or chat_id target"
                    );
                    self.record_delivery_failure(job, "notify_target_missing".to_owned())
                        .await;
                    return;
                };
                let outbound = OutboundMessage {
                    channel: channel.to_owned(),
                    chat_id: chat_id.to_owned(),
                    content: job.payload.message.clone(),
                    reply_to: None,
                    media: vec![],
                    metadata: serde_json::json!({
                        "cron_job_id": job.id,
                        "cron_mode": "notify",
                    }),
                };
                let notified = self.shutdown_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.running.load(Ordering::Relaxed) {
                    warn!(job_id = %job.id, "cron service stopped; deferring notify delivery");
                    return;
                }
                tokio::select! {
                    biased;
                    _ = &mut notified => {
                        warn!(job_id = %job.id, "cron service shut down during notify delivery");
                    }
                    res = outbound_tx.send(outbound) => {
                        match res {
                            Ok(()) => {
                                debug!(
                                    job_id = %job.id,
                                    channel = %channel,
                                    "cron notify delivered verbatim without model turn"
                                );
                                self.complete_delivery(job).await;
                            }
                            Err(e) => {
                                warn!(error = %e, job_id = %job.id, "failed to send cron notify message to outbound bus");
                                self.record_delivery_failure(job, "outbound_channel_closed".to_owned()).await;
                            }
                        }
                    }
                }
                return;
            }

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
                    outcome = delivery.deliver_notify(job) => {
                        match outcome {
                            Ok(()) => self.complete_delivery(job).await,
                            Err(reason) => self.record_delivery_failure(job, reason).await,
                        }
                    }
                }
                return;
            }

            warn!(
                job_id = %job.id,
                channel = ?job.payload.channel,
                "cron notify job fired without an outbound delivery channel"
            );
            self.record_delivery_failure(job, "notify_delivery_unconfigured".to_owned())
                .await;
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
        // service Arc.
        //
        // `biased` with the notify arm FIRST (codex #1612 r6 P2): when
        // shutdown lands between the `running` check and the select's
        // first poll, BOTH arms are ready (the bus may have capacity).
        // Biased polling makes cancellation take precedence deterministically.
        // Because reservation no longer deletes or advances the job before the
        // send succeeds, a failed send preserves `delete_after_run` one-shots
        // for retry instead of silently dropping them.
        let notified = self.shutdown_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.running.load(Ordering::Relaxed) {
            warn!(job_id = %job.id, "cron service stopped; deferring cron delivery");
            return;
        }
        tokio::select! {
            biased;
            _ = &mut notified => {
                warn!(job_id = %job.id, "cron service shut down during delivery; deferring cron message");
            }
            res = self.inbound_tx.send(msg) => {
                match res {
                    Ok(()) => self.complete_delivery(job).await,
                    Err(e) => {
                        warn!(error = %e, job_id = %job.id, "failed to send cron message to bus");
                        self.record_delivery_failure(job, "inbound_channel_closed".to_owned()).await;
                    }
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
                stored.state.delivery_attempts = 0;
                stored.state.delivery_fire_at_ms = None;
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
mod t08_cron_tests {
    use super::*;

    fn temp_store_path(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "octos-cron-t08-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = dir.join("cron.json");
        (dir, store)
    }

    #[tokio::test]
    async fn t08_oneshot_delete_after_run_preserved_on_bus_send_failure() {
        let (dir, store_path) = temp_store_path("oneshot-fail");
        let (inbound_tx, inbound_rx) = mpsc::channel(1);
        // Drop receiver so bus delivery fails.
        drop(inbound_rx);

        let service = std::sync::Arc::new(CronService::new(&store_path, inbound_tx));
        let due_at = Utc::now().timestamp_millis() + 50;
        let job = service
            .add_job_with_tz(
                "one-shot".into(),
                CronSchedule::At { at_ms: due_at },
                CronPayload {
                    message: "fire once".into(),
                    deliver: true,
                    channel: Some("telegram".into()),
                    chat_id: Some("chat-1".into()),
                    mode: CronMode::Agent,
                },
                None,
            )
            .expect("add one-shot job");
        assert!(job.delete_after_run);

        service.start();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        service.stop().await;

        let remaining = service.list_all_jobs();
        let saved: CronStore =
            serde_json::from_str(&std::fs::read_to_string(&store_path).expect("read cron.json"))
                .expect("parse cron.json");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(
            remaining.len(),
            1,
            "one-shot job must be preserved in memory when bus send fails"
        );
        assert_eq!(remaining[0].id, job.id);
        assert_eq!(remaining[0].state.last_status.as_deref(), Some("error"));
        assert!(remaining[0].state.delivery_attempts >= 1);
        assert_eq!(
            saved.jobs.len(),
            1,
            "one-shot job must be preserved on disk when bus send fails"
        );
    }

    #[tokio::test]
    async fn t08_notify_mode_fails_loudly_without_outbound_sink() {
        let (dir, store_path) = temp_store_path("notify-no-sink");
        let (inbound_tx, mut inbound_rx) = mpsc::channel(4);

        let service = std::sync::Arc::new(CronService::new(&store_path, inbound_tx));
        let due_at = Utc::now().timestamp_millis() + 50;
        let job = service
            .add_job_with_tz(
                "notify-no-sink".into(),
                CronSchedule::At { at_ms: due_at },
                CronPayload {
                    message: "standup".into(),
                    deliver: true,
                    channel: Some("telegram".into()),
                    chat_id: Some("chat-1".into()),
                    mode: CronMode::Notify,
                },
                None,
            )
            .expect("add notify job");

        service.start();
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        service.stop().await;

        let inbound = inbound_rx.try_recv();
        let remaining = service.list_all_jobs();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            inbound.is_err(),
            "Notify mode must never send an InboundMessage (LLM turn)"
        );
        assert_eq!(
            remaining.len(),
            1,
            "Notify job without outbound sink must not silently vanish as ok"
        );
        assert_eq!(remaining[0].id, job.id);
        assert_eq!(remaining[0].state.last_status.as_deref(), Some("error"));
    }

    #[tokio::test]
    async fn t08_notify_mode_delivers_verbatim_outbound_without_inbound_llm_turn() {
        let (dir, store_path) = temp_store_path("notify-ok");
        let (inbound_tx, mut inbound_rx) = mpsc::channel(4);
        let (outbound_tx, mut outbound_rx) = mpsc::channel(4);

        let service = std::sync::Arc::new(
            CronService::new(&store_path, inbound_tx).with_outbound(outbound_tx),
        );
        assert!(service.supports_notify_delivery());

        let due_at = Utc::now().timestamp_millis() + 50;
        let job = service
            .add_job_with_tz(
                "standup-reminder".into(),
                CronSchedule::At { at_ms: due_at },
                CronPayload {
                    message: "Daily standup starts now".into(),
                    deliver: true,
                    channel: Some("telegram".into()),
                    chat_id: Some("chat-42".into()),
                    mode: CronMode::Notify,
                },
                None,
            )
            .expect("add notify job");

        service.start();
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(2), outbound_rx.recv())
            .await
            .expect("timed out waiting for notify outbound message")
            .expect("outbound message");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        service.stop().await;

        let inbound = inbound_rx.try_recv();
        let remaining = service.list_all_jobs();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(delivered.channel, "telegram");
        assert_eq!(delivered.chat_id, "chat-42");
        assert_eq!(delivered.content, "Daily standup starts now");
        assert_eq!(delivered.metadata["cron_job_id"], job.id);
        assert_eq!(delivered.metadata["cron_mode"], "notify");
        assert!(
            inbound.is_err(),
            "Notify mode must never invoke an agent LLM turn via inbound_tx"
        );
        assert!(
            remaining.is_empty(),
            "one-shot Notify job should be removed once outbound delivery succeeds"
        );
    }

    #[tokio::test]
    async fn t08_oneshot_delete_after_run_removed_after_bus_send_succeeds() {
        let (dir, store_path) = temp_store_path("oneshot-ok");
        let (inbound_tx, mut inbound_rx) = mpsc::channel(4);

        let service = std::sync::Arc::new(CronService::new(&store_path, inbound_tx));
        let due_at = Utc::now().timestamp_millis() + 50;
        service
            .add_job_with_tz(
                "one-shot-ok".into(),
                CronSchedule::At { at_ms: due_at },
                CronPayload {
                    message: "run once".into(),
                    deliver: true,
                    channel: Some("telegram".into()),
                    chat_id: Some("chat-1".into()),
                    mode: CronMode::Agent,
                },
                None,
            )
            .expect("add one-shot job");

        service.start();
        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), inbound_rx.recv())
            .await
            .expect("timed out waiting for inbound message")
            .expect("inbound message");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        service.stop().await;

        let remaining = service.list_all_jobs();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(msg.content, "run once");
        assert!(
            remaining.is_empty(),
            "one-shot job should be removed after bus send succeeds"
        );
    }
}

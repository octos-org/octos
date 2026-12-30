//! Multi-dimensional monotonic turn budget for the L1 agent loop.
//!
//! Tracks five independent convergence dimensions:
//! 1. Total model calls (`calls`)
//! 2. Consecutive read-only exploration steps (`read_only_calls`, reset ONLY on
//!    successful mutating tool execution or a new user instruction)
//! 3. Cumulative output tokens (`max_output_tokens`)
//! 4. Wall-clock deadline (`deadline`)
//! 5. Compactions per turn (`max_compactions`)
//!
//! A child tool (subagent / workflow worker) draws calls from the same shared
//! budget while leaving room for the parent's final synthesis call.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use octos_llm::Usage;

/// Point-in-time view of every configured budget dimension.
#[derive(Debug, Clone)]
pub struct BudgetSnapshot {
    pub calls_remaining: usize,
    pub calls_total: usize,
    pub read_only_used: usize,
    pub read_only_limit: Option<usize>,
    pub output_tokens_used: u64,
    pub max_output_tokens: Option<u64>,
    pub elapsed: Duration,
    pub total_deadline: Option<Duration>,
    pub remaining_time: Option<Duration>,
    pub compactions_used: usize,
    pub max_compactions: Option<usize>,
}

impl BudgetSnapshot {
    /// Return the first hard-exhausted budget dimension, if any.
    pub fn exhausted_reason(&self) -> Option<&'static str> {
        if self.calls_remaining == 0 {
            return Some("call_budget");
        }
        if let Some(limit) = self.read_only_limit
            && self.read_only_used >= limit
        {
            return Some("read_only_budget");
        }
        if let Some(max_out) = self.max_output_tokens
            && self.output_tokens_used >= max_out
        {
            return Some("output_token_budget");
        }
        if let Some(rem) = self.remaining_time
            && rem.is_zero()
        {
            return Some("time_budget");
        }
        if let Some(max_c) = self.max_compactions
            && self.compactions_used >= max_c
        {
            return Some("compaction_budget");
        }
        None
    }

    /// Return `(dimension_key, human_notice)` when any dimension is at or below
    /// 20% remaining headroom (but not yet exhausted).
    pub fn soft_warning(&self) -> Option<(&'static str, String)> {
        if self.calls_total >= 5 && self.calls_remaining > 0 {
            let threshold = (self.calls_total / 5).max(1);
            if self.calls_remaining <= threshold {
                return Some((
                    "call_budget",
                    format!(
                        "[BUDGET NOTICE] Only {} of {} model calls remain. Begin converging on your final answer and avoid unnecessary exploration.",
                        self.calls_remaining, self.calls_total
                    ),
                ));
            }
        }
        if let Some(limit) = self.read_only_limit
            && limit >= 5
            && self.read_only_used < limit
        {
            let remaining = limit - self.read_only_used;
            if remaining <= (limit / 5).max(1) {
                return Some((
                    "read_only_budget",
                    format!(
                        "[BUDGET NOTICE] Only {remaining} of {limit} consecutive read-only exploration steps remain before wrap-up. Either perform the required edit/action or synthesize your findings now."
                    ),
                ));
            }
        }
        if let Some(max_out) = self.max_output_tokens
            && max_out >= 4_096
            && self.output_tokens_used < max_out
            && self.output_tokens_used >= max_out.saturating_mul(4) / 5
        {
            let remaining = max_out - self.output_tokens_used;
            return Some((
                "output_token_budget",
                format!(
                    "[BUDGET NOTICE] Roughly {remaining} output tokens remain in this turn's budget ({}/{} used). Keep responses concise and conclude soon.",
                    self.output_tokens_used, max_out
                ),
            ));
        }
        if let (Some(total), Some(rem)) = (self.total_deadline, self.remaining_time)
            && !rem.is_zero()
            && !total.is_zero()
            && rem <= total / 5
        {
            return Some((
                "time_budget",
                format!(
                    "[BUDGET NOTICE] About {}s remain in this turn's time budget. Wrap up and verify deliverables now.",
                    rem.as_secs()
                ),
            ));
        }
        if let Some(max_c) = self.max_compactions
            && max_c >= 4
            && self.compactions_used < max_c
            && max_c - self.compactions_used <= (max_c / 5).max(1)
        {
            return Some((
                "compaction_budget",
                format!(
                    "[BUDGET NOTICE] Context has been compacted {} of {} times in this turn. Synthesize your accumulated findings and finish soon.",
                    self.compactions_used, max_c
                ),
            ));
        }
        None
    }
}

#[derive(Default)]
struct Spending {
    usage: Usage,
    reserved_output: u64,
}

/// Model calls a run may still make, multi-dimensional caps, and the tokens it
/// has used. A tool that runs a loop of its own draws on the same budget.
pub struct Budget {
    pub calls: Arc<AtomicUsize>,
    initial_calls: usize,
    read_only_used: Arc<AtomicUsize>,
    is_child: bool,
    read_only_start: usize,
    read_only_limit: Option<usize>,
    max_output_tokens: Option<u64>,
    started_at: Instant,
    deadline: Option<Instant>,
    total_deadline: Option<Duration>,
    compactions_used: Arc<AtomicUsize>,
    compactions_start: usize,
    max_compactions: Option<usize>,
    spending: Arc<Mutex<Spending>>,
}

impl Budget {
    pub fn new(calls: usize) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(calls)),
            initial_calls: calls,
            read_only_used: Arc::default(),
            is_child: false,
            read_only_start: 0,
            read_only_limit: None,
            max_output_tokens: None,
            started_at: Instant::now(),
            deadline: None,
            total_deadline: None,
            compactions_used: Arc::default(),
            compactions_start: 0,
            max_compactions: None,
            spending: Arc::default(),
        }
    }

    pub fn with_read_only_limit(mut self, limit: Option<usize>) -> Self {
        self.read_only_limit = limit.filter(|&n| n > 0);
        self
    }

    pub fn with_max_output_tokens(mut self, max_output_tokens: Option<u64>) -> Self {
        self.max_output_tokens = max_output_tokens.filter(|&n| n > 0);
        self
    }

    pub fn with_deadline_duration(mut self, duration: Option<Duration>) -> Self {
        self.total_deadline = duration.filter(|d| !d.is_zero());
        self.deadline = self.total_deadline.map(|d| self.started_at + d);
        self
    }

    pub fn with_max_compactions(mut self, max_compactions: Option<usize>) -> Self {
        self.max_compactions = max_compactions.filter(|&n| n > 0);
        self
    }

    /// Atomically consume one model call from the remaining budget.
    /// Returns `false` when exhausted without underflowing.
    pub fn take_call(&self) -> bool {
        self.calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |calls| {
                calls.checked_sub(1)
            })
            .is_ok()
    }

    /// All concurrent workers observe the same exploration streak. Only the
    /// owning turn can clear it on a new instruction or successful mutation.
    pub fn record_read_only_step(&self) {
        self.read_only_used.fetch_add(1, Ordering::AcqRel);
    }

    pub fn reset_read_only(&self) {
        if !self.is_child {
            self.read_only_used.store(0, Ordering::Release);
        }
    }

    pub fn read_only_used(&self) -> usize {
        self.read_only_used
            .load(Ordering::Acquire)
            .saturating_sub(self.read_only_start)
    }

    /// Claim the compaction before changing history, including across siblings.
    pub fn record_compaction(&self) -> bool {
        self.add_compactions(1)
    }

    pub fn add_compactions(&self, count: usize) -> bool {
        self.compactions_used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                let next = used.checked_add(count)?;
                self.max_compactions
                    .is_none_or(|limit| next.saturating_sub(self.compactions_start) <= limit)
                    .then_some(next)
            })
            .is_ok()
    }

    pub fn compactions_used(&self) -> usize {
        self.compactions_used
            .load(Ordering::Acquire)
            .saturating_sub(self.compactions_start)
    }

    /// Only the parent owns the extra synthesis request. A worker's final
    /// response must fit within its reservation.
    pub(crate) fn take_wrap_up(&self) -> bool {
        self.remaining_output_tokens() != Some(0) && (!self.is_child || self.take_call())
    }

    /// Remaining output token allowance after deductions for in-flight workers.
    pub fn remaining_output_tokens(&self) -> Option<u64> {
        let max_out = self.max_output_tokens?;
        let spent = self.spending.lock().unwrap_or_else(|e| e.into_inner());
        Some(
            max_out
                .saturating_sub(spent.reserved_output)
                .saturating_sub(spent.usage.output_tokens),
        )
    }

    /// Wall-clock deadline instant, if configured.
    pub fn deadline_instant(&self) -> Option<Instant> {
        self.deadline
    }

    /// Credit conservative estimated output tokens when an attempt was aborted,
    /// reset, or stalled before the provider reported terminal `Usage`.
    pub fn credit_partial_output(attempt: &mut Usage, streamed_bytes: usize) {
        if attempt.output_tokens == 0 && streamed_bytes > 0 {
            attempt.output_tokens = ((streamed_bytes as u64).div_ceil(4)).max(1);
        }
    }

    /// Derive a child inheriting the turn deadline and shared progress counts.
    pub fn derive_child(&self, reserved_calls: usize) -> Option<Self> {
        let snap = self.snapshot();
        if reserved_calls == 0 || snap.exhausted_reason().is_some() {
            return None;
        }
        Some(Self {
            calls: Arc::new(AtomicUsize::new(reserved_calls)),
            initial_calls: reserved_calls,
            read_only_used: self.read_only_used.clone(),
            is_child: true,
            read_only_start: self.read_only_start + snap.read_only_used,
            read_only_limit: snap.read_only_limit.map(|n| n - snap.read_only_used),
            max_output_tokens: snap.max_output_tokens.map(|n| n - snap.output_tokens_used),
            started_at: self.started_at,
            deadline: self.deadline,
            total_deadline: self.total_deadline,
            compactions_used: self.compactions_used.clone(),
            compactions_start: self.compactions_start + snap.compactions_used,
            max_compactions: snap.max_compactions.map(|n| n - snap.compactions_used),
            spending: Arc::default(),
        })
    }

    pub fn add(&self, usage: Usage) {
        self.spending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage += usage;
    }

    pub fn usage(&self) -> Usage {
        self.spending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .usage
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let now = Instant::now();
        let spent = self.spending.lock().unwrap_or_else(|e| e.into_inner());
        BudgetSnapshot {
            calls_remaining: self.calls.load(Ordering::Acquire),
            calls_total: self.initial_calls,
            read_only_used: self.read_only_used(),
            read_only_limit: self.read_only_limit,
            output_tokens_used: spent.usage.output_tokens,
            max_output_tokens: self
                .max_output_tokens
                .map(|n| n.saturating_sub(spent.reserved_output)),
            elapsed: now.saturating_duration_since(self.started_at),
            total_deadline: self.total_deadline,
            remaining_time: self.deadline.map(|d| d.saturating_duration_since(now)),
            compactions_used: self.compactions_used(),
            max_compactions: self.max_compactions,
        }
    }
}

/// Calls and output allocated to a worker. Cancellation returns the unused
/// share and charges actual usage exactly once, just like normal completion.
pub struct BudgetShare {
    pub child: Budget,
    parent_calls: Arc<AtomicUsize>,
    parent_spending: Arc<Mutex<Spending>>,
}

impl BudgetShare {
    pub fn reserve(parent: &Budget, cap: usize) -> Option<Self> {
        Self::reserve_inner(parent, cap, None)
    }

    /// Reserve calls and output tokens for a worker whose expected per-worker
    /// output demand (`desired_output`) is known alongside the number of
    /// concurrent `peer_slots` sharing the remaining pool (including this one).
    ///
    /// Unlike [`Self::reserve`], this avoids dividing a large turn output cap
    /// across hundreds of unused `parent.calls` (which would starve single-call
    /// workers like map/reduce stages down to ~1K tokens), while still capping
    /// concurrent reservations so the parent always retains output headroom.
    pub fn reserve_with_output(
        parent: &Budget,
        cap: usize,
        desired_output: u64,
        peer_slots: usize,
    ) -> Option<Self> {
        Self::reserve_inner(
            parent,
            cap,
            Some((desired_output.max(1), peer_slots.max(1))),
        )
    }

    fn reserve_inner(
        parent: &Budget,
        cap: usize,
        output_request: Option<(u64, usize)>,
    ) -> Option<Self> {
        let mut child = parent.derive_child(cap)?;
        let mut spent = parent.spending.lock().unwrap_or_else(|e| e.into_inner());
        let available = parent.max_output_tokens.map(|limit| {
            limit
                .saturating_sub(spent.reserved_output)
                .saturating_sub(spent.usage.output_tokens)
        });
        // Reserve calls and output while keeping at least one call and its
        // token allowance available for the parent's final response.
        let calls = parent
            .calls
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |calls| {
                let take = calls.saturating_sub(1).min(cap);
                if take == 0 {
                    return None;
                }
                if let Some(remaining) = available {
                    if remaining < 2 {
                        return None;
                    }
                    let proportional =
                        (u128::from(remaining) * take as u128 / calls as u128) as u64;
                    let share = match output_request {
                        Some((desired, peer_slots)) => {
                            let fair = remaining / (peer_slots as u64 + 1);
                            let ceiling = desired.max(proportional);
                            fair.max(proportional).min(ceiling).min(remaining - 1)
                        }
                        None => proportional,
                    };
                    child.max_output_tokens = Some(share.max(1));
                }
                Some(calls - take)
            })
            .ok()?;
        spent.reserved_output += child.max_output_tokens.unwrap_or_default();
        child.initial_calls = (calls - 1).min(cap);
        child.calls.store(child.initial_calls, Ordering::Release);
        Some(Self {
            child,
            parent_calls: parent.calls.clone(),
            parent_spending: parent.spending.clone(),
        })
    }

    pub fn spent(&self) -> usize {
        self.child
            .initial_calls
            .saturating_sub(self.child.calls.load(Ordering::Acquire))
    }
}

impl Drop for BudgetShare {
    fn drop(&mut self) {
        let mut spent = self
            .parent_spending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        spent.reserved_output -= self.child.max_output_tokens.unwrap_or_default();
        spent.usage += self.child.usage();
        self.parent_calls
            .fetch_add(self.child.calls.load(Ordering::Acquire), Ordering::AcqRel);
    }
}

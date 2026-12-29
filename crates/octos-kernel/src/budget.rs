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
        Mutex,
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

/// Model calls a run may still make, multi-dimensional caps, and the tokens it
/// has used. A tool that runs a loop of its own draws on the same budget.
pub struct Budget {
    pub calls: AtomicUsize,
    initial_calls: usize,
    read_only_used: AtomicUsize,
    read_only_limit: Option<usize>,
    max_output_tokens: Option<u64>,
    started_at: Instant,
    deadline: Option<Instant>,
    total_deadline: Option<Duration>,
    compactions_used: AtomicUsize,
    max_compactions: Option<usize>,
    usage: Mutex<Usage>,
}

impl Budget {
    pub fn new(calls: usize) -> Self {
        Self {
            calls: AtomicUsize::new(calls),
            initial_calls: calls,
            read_only_used: AtomicUsize::new(0),
            read_only_limit: None,
            max_output_tokens: None,
            started_at: Instant::now(),
            deadline: None,
            total_deadline: None,
            compactions_used: AtomicUsize::new(0),
            max_compactions: None,
            usage: Mutex::new(Usage::default()),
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

    /// Record one consecutive read-only exploration step.
    pub fn record_read_only_step(&self) {
        self.read_only_used.fetch_add(1, Ordering::AcqRel);
    }

    /// Reset the consecutive read-only step counter after a real mutating tool
    /// succeeded or a new user instruction arrived.
    pub fn reset_read_only(&self) {
        self.read_only_used.store(0, Ordering::Release);
    }

    /// Record one compaction event in this turn.
    pub fn record_compaction(&self) {
        self.compactions_used.fetch_add(1, Ordering::AcqRel);
    }

    /// Add compaction counts rolled back from a child subagent/worker.
    pub fn add_compactions(&self, count: usize) {
        if count > 0 {
            self.compactions_used.fetch_add(count, Ordering::AcqRel);
        }
    }

    /// Number of compactions recorded so far on this budget.
    pub fn compactions_used(&self) -> usize {
        self.compactions_used.load(Ordering::Acquire)
    }

    /// Number of consecutive read-only steps currently recorded on this budget.
    pub fn read_only_used(&self) -> usize {
        self.read_only_used.load(Ordering::Acquire)
    }

    /// Add consecutive read-only steps performed by a read-only child without
    /// resetting the parent's exploration counter.
    pub fn add_read_only_steps(&self, steps: usize) {
        if steps > 0 {
            self.read_only_used.fetch_add(steps, Ordering::AcqRel);
        }
    }

    /// Remaining output token allowance in this turn, if bounded.
    pub fn remaining_output_tokens(&self) -> Option<u64> {
        let max_out = self.max_output_tokens?;
        Some(max_out.saturating_sub(self.usage().output_tokens))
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

    /// Derive a child budget inheriting ALL remaining parent dimensions (wall-clock
    /// deadline, remaining output tokens, remaining read-only steps, and remaining
    /// compactions). Returns `None` if the parent is already exhausted on any dimension.
    pub fn derive_child(&self, reserved_calls: usize) -> Option<Self> {
        let snap = self.snapshot();
        if snap.remaining_time.is_some_and(|r| r.is_zero()) {
            return None;
        }
        let child_max_out = match snap.max_output_tokens {
            Some(max_out) => {
                let rem = max_out.saturating_sub(snap.output_tokens_used);
                if rem == 0 {
                    return None;
                }
                Some(rem)
            }
            None => None,
        };
        let child_read_only = match snap.read_only_limit {
            Some(limit) => {
                let rem = limit.saturating_sub(snap.read_only_used);
                if rem == 0 {
                    return None;
                }
                Some(rem)
            }
            None => None,
        };
        let child_compactions = match snap.max_compactions {
            Some(limit) => {
                let rem = limit.saturating_sub(snap.compactions_used);
                if rem == 0 {
                    return None;
                }
                Some(rem)
            }
            None => None,
        };
        Some(Self {
            calls: AtomicUsize::new(reserved_calls),
            initial_calls: reserved_calls,
            read_only_used: AtomicUsize::new(0),
            read_only_limit: child_read_only,
            max_output_tokens: child_max_out,
            started_at: self.started_at,
            deadline: self.deadline,
            total_deadline: self.total_deadline,
            compactions_used: AtomicUsize::new(0),
            max_compactions: child_compactions,
            usage: Mutex::new(Usage::default()),
        })
    }

    pub fn add(&self, usage: Usage) {
        *self.usage.lock().unwrap_or_else(|e| e.into_inner()) += usage;
    }

    pub fn usage(&self) -> Usage {
        *self.usage.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn snapshot(&self) -> BudgetSnapshot {
        let now = Instant::now();
        let usage = self.usage();
        BudgetSnapshot {
            calls_remaining: self.calls.load(Ordering::Acquire),
            calls_total: self.initial_calls,
            read_only_used: self.read_only_used.load(Ordering::Acquire),
            read_only_limit: self.read_only_limit,
            output_tokens_used: usage.output_tokens,
            max_output_tokens: self.max_output_tokens,
            elapsed: now.saturating_duration_since(self.started_at),
            total_deadline: self.total_deadline,
            remaining_time: self.deadline.map(|d| d.saturating_duration_since(now)),
            compactions_used: self.compactions_used.load(Ordering::Acquire),
            max_compactions: self.max_compactions,
        }
    }
}

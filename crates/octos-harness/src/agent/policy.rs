use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use octos_kernel::{Budget, BudgetSnapshot, Failure, Output, Recover};
use octos_llm::{Effort, Error, LlmProvider, Message, Options, StopReason, ToolCall, Usage};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::stall::RepeatTracker;
use super::{AgentConfig, Compaction, Context, Hook, Told, TurnEvent};
use crate::{context, context_aging, summary, tools};

/// Maximum consecutive failed or non-shrinking summary compactions before
/// tripping the circuit breaker to fast in-place trim for the rest of the turn.
const MAX_SUMMARY_FAILURES: u8 = 3;

/// Background 70%-threshold async compaction task.
pub(super) struct BgSummaryTask {
    pub(super) task_at_spawn: usize,
    pub(super) handle: tokio::task::JoinHandle<(Option<summary::SummarySlice>, Usage)>,
}

/// What this product does around the loop: keep the request within the
/// context window, recover once from each of three model-side failures, stop a
/// model that repeats a call, ask before a call that changes something.
pub(super) struct Policy<'a> {
    pub(super) config: &'a AgentConfig,
    pub(super) host: &'a dyn Hook,
    pub(super) workspace: &'a Path,
    pub(super) system: &'a str,
    pub(super) vision: &'a Mutex<Option<usize>>,
    /// Estimated tokens of the system prompt and the tool declarations.
    pub(super) fixed: usize,
    /// For the summary call of [`Compaction::Summary`] (also cloned for 70% async compaction).
    pub(super) provider: Arc<dyn LlmProvider>,
    pub(super) context: Option<&'a Context>,
    pub(super) budget: &'a Budget,
    pub(super) reasoning_off: &'a AtomicBool,
    pub(super) cancel: &'a CancellationToken,
    pub(super) file_cache: Arc<tools::file_cache::FileStateCache>,
    pub(super) file_tracker: Arc<Mutex<context_aging::FileTracker>>,
    pub(super) plan: Arc<Mutex<Vec<octos_kernel::PlanItem>>>,
    pub(super) extensions: &'a [Arc<dyn crate::extensions::AgentExtension>],
    pub(super) exec_policy: crate::exec_policy::ExecPolicyRules,
    pub(super) parent_snapshot: Option<Arc<Mutex<super::subagent::ParentForkSnapshot>>>,
    pub(super) state: Mutex<State>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) started_at: Option<std::time::Instant>,
    pub(super) deadline_nudged: bool,
    pub(super) deadline_nudged_this_request: bool,
    pub(super) wrap_up_remaining: Option<std::time::Duration>,
    /// Where the current task starts in the session; compaction keeps it.
    pub(super) task: usize,
    /// The task as first given, once a summary has taken its message's place.
    pub(super) task_text: Option<String>,
    /// Baseline options for this turn (preserving worker `model_override`).
    pub(super) base_model: Options,
    /// The options of the next request; a cut-off reply changes them.
    pub(super) model: Options,
    pub(super) image_limit: usize,
    /// Tokens the session may take in the request being sent.
    pub(super) budget: usize,
    /// Sticky upper bound set after provider context-overflow recovery so
    /// subsequent iterations in the same turn do not re-inflate past it.
    pub(super) overflow_budget: Option<usize>,
    /// Heuristic history token estimate captured right before the last request.
    pub(super) last_est_history: Option<usize>,
    /// Actual prompt tokens (`input_tokens + cache_read_tokens`) reported by
    /// the provider on the last `ModelResponse`, used to calibrate compaction.
    pub(super) last_actual_prompt: Option<usize>,
    pub(super) recovered_images: bool,
    pub(super) context_retries: u8,
    pub(super) recovered_tokens: bool,
    /// True when `fit_output_cap` lowered `max_output_tokens` on the last request
    /// due to large context occupancy, so `MaxTokens` triggers compaction before
    /// altering effort or failing.
    pub(super) output_cap_was_lowered: bool,
    /// One-shot flag requesting immediate compaction on the next `before_request`
    /// after a lowered-cap `MaxTokens` truncation.
    pub(super) force_compact_next: bool,
    /// Only the uninterrupted reasoning suffix of the current request.
    pub(super) reasoning: Vec<u8>,
    /// Total uninterrupted reasoning bytes emitted before any visible text/tool call
    /// in the current request (bounds non-periodic reasoning monologues).
    pub(super) reasoning_bytes: usize,
    /// Instant when uninterrupted reasoning began in the current request.
    pub(super) reasoning_started_at: Option<std::time::Instant>,
    /// A successful tool call must not switch a stalled model straight back
    /// into the same reasoning mode. A new instruction restores the baseline.
    pub(super) recovery_mode: RecoveryMode,
    /// Monotonically pinned effort for the remainder of the current turn so
    /// reasoning effort never oscillates mid-turn and invalidates KV prefixes.
    pub(super) pinned_effort: Option<Effort>,
    /// Only valid for the terminal MaxTokens event of this request.
    pub(super) truncated_route: Option<(u32, Option<u32>)>,
    /// Consecutive empty replies without an intervening tool call or visible answer.
    pub(super) consecutive_empty_retries: u8,
    /// Total empty replies recovered within this turn (hard ceiling).
    pub(super) total_empty_retries: u8,
    pub(super) nudged_plan_only: bool,
    /// One-shot temperature bump on the next model call after skipping a repeated
    /// identical tool call, breaking greedy/low-temperature repetition attractors.
    pub(super) loop_nudge_temp: bool,
    pub(super) repeats: RepeatTracker,
    pub(super) fork_points: Vec<usize>,
    /// Tool-round watermark for 20-round stepped prefix-stable tool-output aging.
    pub(super) last_aged_round: usize,
    /// Consecutive summary compaction failures/non-shrinks (circuit breaker at 3).
    pub(super) summary_failures: u8,
    /// Optional non-blocking 70% background summary compaction task.
    pub(super) bg_summary: Option<BgSummaryTask>,
    /// Budget dimensions that have already emitted a 20%-remaining soft notice.
    pub(super) warned_budget_dims: HashSet<&'static str>,
    /// A nudge applies to the next request only.
    pub(super) pending_stall_nudge: Option<String>,
    /// Count of consecutive stalled multi-call batches before forcing Final wrap-up.
    pub(super) batch_stall_count: u8,
    pub(super) delivery_nudged: bool,
    pub(super) stop: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryMode {
    #[default]
    Requested,
    Direct,
    Final,
}

impl State {
    // A rewritten history can still have the original task index while the
    // summary range and fork points refer to different messages.
    fn history_rewritten(&mut self, history: &[Message]) {
        self.fork_points.clear();
        self.last_aged_round = context_aging::count_tool_rounds(history);
        if let Some(bg) = self.bg_summary.take() {
            bg.handle.abort();
        }
    }

    pub(super) fn new_instruction(&mut self) {
        self.repeats = RepeatTracker::default();
        self.loop_nudge_temp = false;
        self.consecutive_empty_retries = 0;
        self.total_empty_retries = 0;
        self.recovery_mode = RecoveryMode::Requested;
        self.pinned_effort = None;
        self.output_cap_was_lowered = false;
        self.force_compact_next = false;
        self.warned_budget_dims.clear();
        self.pending_stall_nudge = None;
        self.batch_stall_count = 0;
        self.delivery_nudged = false;
        self.restore_model();
    }

    pub(super) fn restore_model(&mut self) {
        self.model.clone_from(&self.base_model);
        if self.recovery_mode != RecoveryMode::Requested {
            self.model.effort = Some(Effort::Off);
            self.pinned_effort = Some(Effort::Off);
        } else if let Some(pinned) = self.pinned_effort {
            self.model.effort = Some(pinned);
        }
        self.recovered_tokens = false;
    }

    pub(super) fn stalled_reasoning(&mut self, host: &dyn Hook) -> Recover {
        match self.recovery_mode {
            RecoveryMode::Requested if self.model.effort != Some(Effort::Off) => self.retry_as(
                host,
                RecoveryMode::Direct,
                "Model reasoning stalled. Continuing this turn with reasoning disabled.",
            ),
            RecoveryMode::Requested | RecoveryMode::Direct => self.retry_as(
                host,
                RecoveryMode::Final,
                "The model is still reasoning. Requesting a final answer using the results so far.",
            ),
            RecoveryMode::Final => Recover::Fail((
                "reasoning_loop",
                "The model could not finish a final answer after reasoning was disabled.".into(),
            )),
        }
    }

    pub(super) fn retry_as(
        &mut self,
        host: &dyn Hook,
        mode: RecoveryMode,
        message: &str,
    ) -> Recover {
        self.recovery_mode = mode;
        self.restore_model();
        host.event(TurnEvent::Warning {
            message: message.into(),
        });
        Recover::Retry
    }
}

const MAX_CONSECUTIVE_EMPTY_RETRIES: u8 = 1;
pub(super) const MAX_TOTAL_EMPTY_RETRIES: u8 = 6;

#[async_trait]
impl octos_kernel::Hook for Policy<'_> {
    fn pending_input(&self) -> Option<&crate::PendingInput> {
        self.host.pending_input()
    }

    fn on_input(&self, text: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .new_instruction();
        self.host.on_input(text);
    }

    fn on_follow_up(&self, text: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .new_instruction();
        self.host.on_follow_up(text);
    }

    fn follow_up_mode(&self) -> octos_kernel::QueueDeliveryMode {
        self.host.follow_up_mode()
    }

    fn reply_instructions(&self) -> Option<&str> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.recovery_mode == RecoveryMode::Final).then_some(
            "Give a concise final answer in the user's language using the results already obtained. \
             Clearly identify anything unfinished or unverified. Do not claim work was completed \
             unless the results show it. No tools are available for this response."
        )
    }

    fn event(&self, event: TurnEvent) {
        if matches!(&event, TurnEvent::Reset | TurnEvent::Text { .. }) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.reasoning.clear();
            if matches!(&event, TurnEvent::Reset) {
                state.reasoning_bytes = 0;
                state.reasoning_started_at = None;
            }
        }
        if let TurnEvent::Telemetry { data } = &event
            && data.get("phase").and_then(Value::as_str) == Some("route_truncation")
        {
            let positive = |key: &str| {
                data.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
            };
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .truncated_route =
                positive("max_output_tokens").map(|sent| (sent, positive("next_route_limit")));
        }
        if let TurnEvent::ModelResponse { usage, .. } = &event {
            let actual = usage.input_tokens.saturating_add(usage.cache_read_tokens) as usize;
            if actual > 0 {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.last_actual_prompt = Some(actual);
            }
        }
        self.host.event(event);
    }

    /// The provider may keep the context ready while the tools run.
    fn before_batch(&self, _calls: &[ToolCall]) {
        if let Some(context) = self.context {
            context.tell(Told::ToolsRun);
        }
    }

    fn request_nudge(&self) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stall_nudge) = state.pending_stall_nudge.take() {
            return Some(stall_nudge);
        }
        let remaining = state.wrap_up_remaining?;
        if state.deadline_nudged {
            return None;
        }
        state.deadline_nudged = true;
        state.deadline_nudged_this_request = true;
        Some(format!(
            "[TIME BUDGET] About {}s remain in this turn's time budget. Finish and verify the requested work now. Avoid new exploration and large outputs.",
            remaining.as_secs()
        ))
    }

    fn budget_notice(&self, snapshot: &BudgetSnapshot) -> Option<String> {
        let (dim, notice) = snapshot.soft_warning()?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.warned_budget_dims.insert(dim) {
            Some(notice)
        } else {
            None
        }
    }

    fn wrap_up_instructions(&self, reason: &str) -> Option<String> {
        Some(format!(
            "Turn budget reached ({reason}). Give a concise, grounded final answer in the user's \
             language using the evidence and deliverables already obtained. Clearly identify \
             anything unfinished or unverified. Do not invent facts or claim unverified work was \
             completed. No tools are available for this final response."
        ))
    }

    fn before_stream(&self, iteration: usize, options: &Options) {
        self.reasoning_off
            .store(options.effort == Some(Effort::Off), Ordering::Relaxed);
        let (
            base_max_output_tokens,
            wrap_up_active,
            wrap_up_injected,
            recovered_tokens,
            remaining_secs,
        ) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                state.base_model.max_output_tokens,
                state.wrap_up_remaining.is_some(),
                state.deadline_nudged_this_request,
                state.recovered_tokens,
                state.wrap_up_remaining.map(|d| d.as_secs()),
            )
        };
        self.host.event(TurnEvent::Telemetry {
            data: serde_json::json!({
                "phase": "request_budget",
                "iteration": iteration,
                "request_max_output_tokens": options.max_output_tokens,
                "base_max_output_tokens": base_max_output_tokens,
                "wrap_up_active": wrap_up_active,
                "wrap_up_injected": wrap_up_injected,
                "recovered_tokens": recovered_tokens,
                "remaining_secs": remaining_secs,
                "deadline_secs": self.config.deadline_secs,
                "reasoning_off": matches!(options.effort, Some(Effort::Off)),
            }),
        });
    }

    async fn before_request(&self, history: &mut Vec<Message>, options: &mut Options) {
        // Step 1: Prefix-cache-stable 20-round stepped tool-output aging (> 64K tokens).
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.repeats.instruction.is_none()
                && let Some(message) = history.last()
                && message.role == octos_llm::Role::User
            {
                state.repeats.instruction = Some(summary::first_text(message));
            }
            let aged = context_aging::age_tool_outputs(history, &mut state.last_aged_round);
            if aged > 0 {
                // A range can only be abbreviated while its body remains visible.
                self.file_cache.clear();
                state.last_actual_prompt = None;
            }
        }
        // Step 2: Harvest any completed 70% background async compaction before budgeting.
        let mut compacted_now = false;
        let ready_bg = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .bg_summary
                .as_ref()
                .is_some_and(|bg| bg.handle.is_finished())
            {
                state.bg_summary.take()
            } else {
                None
            }
        };
        if let Some(bg) = ready_bg
            && let Ok((Some(slice), usage)) = bg.handle.await
            && slice.end <= history.len()
        {
            let tokens_before = context::estimate(history);
            let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.task == bg.task_at_spawn && self.budget.record_compaction() {
                let first = || summary::first_text(&history[state.task]);
                let text = (slice.start <= state.task && state.task < slice.end)
                    .then(|| state.task_text.get_or_insert_with(first).clone());
                if let Some(removed) = summary::apply_range_if_shrunk(
                    history,
                    slice.start,
                    slice.end,
                    text.as_deref(),
                    &slice.body,
                ) {
                    if state.task >= slice.end {
                        state.task = state.task.saturating_sub(removed);
                    } else if state.task >= slice.start {
                        state.task = slice.start;
                    }
                    state.summary_failures = 0;
                    compacted_now = true;
                    self.file_cache.clear();
                    self.host
                        .event(compacted("summary", tokens_before, history, usage));
                }
            }
        }

        let est_history = context::estimate(history);
        let (budget, task, over, est_budget, calibrated_input, summary_allowed) = {
            let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.reasoning.clear();
            state.reasoning_bytes = 0;
            state.reasoning_started_at = None;
            state.truncated_route = None;
            state.deadline_nudged_this_request = false;
            // Compute compaction trigger without subtracting `max_output_tokens`
            // on large windows (`min(90% * window, window - 32768)`), preventing
            // premature compaction when `max_output_tokens` is 64K-256K while
            // keeping small-window (<64K) headroom intact.
            let total_trigger = if self.config.context_window >= 65_536 {
                let ninety_pct = self.config.context_window.saturating_mul(9) / 10;
                let minus_margin = self.config.context_window.saturating_sub(32_768);
                ninety_pct.min(minus_margin)
            } else {
                let divisor = if state.recovered_tokens { 2 } else { 4 };
                let reserve_cap = (self.config.context_window / divisor).max(OUTPUT_RESERVE_FLOOR);
                let output_reserve = (state.model.max_output_tokens as usize).min(reserve_cap);
                self.config.context_window.saturating_sub(output_reserve)
            };
            let mut budget = total_trigger
                .saturating_sub(self.fixed)
                .max(MIN_HISTORY_BUDGET);
            if let Some(cap) = state.overflow_budget {
                budget = budget.min(cap);
            }
            state.budget = budget;
            let force_compact = std::mem::take(&mut state.force_compact_next);
            let total_budget = budget.saturating_add(self.fixed);
            // Consume each provider usage sample once so a subsequent response without
            // usage never reuses a stale `last_actual_prompt` against an updated baseline.
            let calibrated_total = match (state.last_actual_prompt.take(), state.last_est_history) {
                (Some(actual_prompt), Some(prev_est)) => {
                    let delta = est_history.saturating_sub(prev_est);
                    Some(actual_prompt.saturating_add(delta))
                }
                _ => None,
            };
            let (over, est_budget) = if force_compact {
                let target = est_history.saturating_mul(3) / 4;
                (true, target.min(budget).max(MIN_HISTORY_BUDGET))
            } else if let Some(effective_total) = calibrated_total {
                let over = effective_total > total_budget;
                let est_budget = if over {
                    let effective_history = effective_total.saturating_sub(self.fixed).max(1);
                    let upper = est_history.saturating_sub(1).max(768) as u128;
                    ((est_history as u128).saturating_mul(budget as u128)
                        / (effective_history as u128))
                        .clamp(768, upper) as usize
                } else {
                    budget
                };
                (over, est_budget)
            } else {
                (est_history > budget, budget)
            };
            let summary_allowed = state.summary_failures < MAX_SUMMARY_FAILURES;
            (
                state.budget,
                state.task,
                over,
                est_budget,
                calibrated_total,
                summary_allowed,
            )
        };
        let over = over && (compacted_now || self.budget.record_compaction());
        let cut = match (self.config.compaction, over && summary_allowed) {
            (Compaction::Summary, true) => summary::cut(history, est_budget),
            _ => None,
        };
        // What a summary that did not come used; the trim that follows says it.
        let mut failed = None;
        if let Some(cut) = cut {
            let window = self.config.context_window;
            let summary_model = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .base_model
                .clone();
            let output_cap = [
                self.config.max_output_tokens_cap,
                Some(summary_model.max_output_tokens),
            ]
            .into_iter()
            .flatten()
            .filter(|&n| n > 0)
            .min();
            let mut file_tags = self
                .file_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render_tags();
            let plan_tag =
                tools::plan::render_plan_tag(&self.plan.lock().unwrap_or_else(|e| e.into_inner()));
            if !plan_tag.is_empty() {
                if !file_tags.is_empty() {
                    file_tags.push('\n');
                }
                file_tags.push_str(&plan_tag);
            }
            let ext_notes = render_extension_compact_notes(self.extensions, history.len());
            if !ext_notes.is_empty() {
                if !file_tags.is_empty() {
                    file_tags.push('\n');
                }
                file_tags.push_str(&ext_notes);
            }
            let written = summary::write_anti_amnesia(
                &*self.provider,
                &history[..cut],
                task,
                &file_tags,
                summary::WriteOptions {
                    window,
                    budget,
                    effort: summary_model.effort,
                    output_cap,
                },
                self.budget,
                self.cancel,
            );
            match written.await {
                (Some(slice), usage) => {
                    let tokens_before = context::estimate(history);
                    let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
                    // The task stays word for word, above the summary, ONLY when the
                    // summarized slice actually contains `task`.
                    let first = || summary::first_text(&history[task]);
                    let text = (slice.start <= task && task < slice.end)
                        .then(|| state.task_text.get_or_insert_with(first).clone());
                    if let Some(removed) = summary::apply_range_if_shrunk(
                        history,
                        slice.start,
                        slice.end,
                        text.as_deref(),
                        &slice.body,
                    ) {
                        if state.task >= slice.end {
                            state.task = state.task.saturating_sub(removed);
                        } else if state.task >= slice.start {
                            state.task = slice.start;
                        }
                        state.summary_failures = 0;
                        compacted_now = true;
                        self.file_cache.clear();
                        self.host
                            .event(compacted("summary", tokens_before, history, usage));
                    } else {
                        state.summary_failures = state.summary_failures.saturating_add(1);
                        failed = Some(usage);
                    }
                }
                (None, usage) => {
                    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    state.summary_failures = state.summary_failures.saturating_add(1);
                    failed = Some(usage);
                }
            }
        }
        // Whatever still does not fit is trimmed: a single long tool result,
        // or the whole session when no summary could be written. When a partial
        // summary already shrank history, never aggressively halve preserved
        // unsummarized messages below `est_budget`.
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let tokens_before = context::estimate(history);
        let still_over = over && (!compacted_now || tokens_before > est_budget);
        let trim_target = if compacted_now {
            est_budget
        } else {
            est_budget / 2
        };
        let trimmed = if still_over || failed.is_some() {
            context::compact(history, &mut state.task, est_budget, trim_target)
        } else {
            false
        };
        compacted_now |= trimmed;
        if trimmed {
            self.file_cache.clear();
        }
        match failed {
            Some(usage) => self
                .host
                .event(compacted("fallback", tokens_before, history, usage)),
            None if trimmed => {
                self.host
                    .event(compacted("trim", tokens_before, history, Usage::default()))
            }
            None => {}
        }
        context::limit_images(history, state.image_limit);
        if compacted_now {
            state.last_actual_prompt = None;
            state.history_rewritten(history);
        } else if self.config.compaction == Compaction::Summary
            && self.config.context_window >= 65_536
            && state.summary_failures < MAX_SUMMARY_FAILURES
            && state.bg_summary.is_none()
            && est_history >= 32_000
            && est_history >= budget.saturating_mul(7) / 10
            && let Some(bg_cut) = summary::cut(history, budget)
            && let Some(bg_budget) = octos_kernel::BudgetShare::reserve_with_output(
                self.budget,
                4,
                u64::from(
                    [
                        self.config.max_output_tokens_cap,
                        Some(state.base_model.max_output_tokens),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|&n| n > 0)
                    .min()
                    .unwrap_or(16_384),
                )
                .saturating_mul(4),
                1,
            )
        {
            // Step 4: Spawn non-blocking 70% background summary compaction so
            // long exploratory turns compact seamlessly without foreground stall.
            let older_snapshot = history[..bg_cut].to_vec();
            let provider = self.provider.clone();
            let window = self.config.context_window;
            let base_model = state.base_model.clone();
            let output_cap = [
                self.config.max_output_tokens_cap,
                Some(base_model.max_output_tokens),
            ]
            .into_iter()
            .flatten()
            .filter(|&n| n > 0)
            .min();
            let mut file_tags = self
                .file_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .render_tags();
            let plan_tag =
                tools::plan::render_plan_tag(&self.plan.lock().unwrap_or_else(|e| e.into_inner()));
            if !plan_tag.is_empty() {
                if !file_tags.is_empty() {
                    file_tags.push('\n');
                }
                file_tags.push_str(&plan_tag);
            }
            let ext_notes = render_extension_compact_notes(self.extensions, history.len());
            if !ext_notes.is_empty() {
                if !file_tags.is_empty() {
                    file_tags.push('\n');
                }
                file_tags.push_str(&ext_notes);
            }
            let task_at_spawn = state.task;
            let cancel = self.cancel.clone();
            let handle = tokio::spawn(async move {
                summary::write_anti_amnesia(
                    &*provider,
                    &older_snapshot,
                    task_at_spawn,
                    &file_tags,
                    summary::WriteOptions {
                        window,
                        budget,
                        effort: base_model.effort,
                        output_cap,
                    },
                    &bg_budget.child,
                    &cancel,
                )
                .await
            });
            state.bg_summary = Some(BgSummaryTask {
                task_at_spawn,
                handle,
            });
        }
        state.last_est_history = Some(context::estimate(history));
        state.wrap_up_remaining = self.config.deadline_secs.and_then(|secs| {
            let elapsed = state.started_at?.elapsed();
            let left = std::time::Duration::from_secs(secs).saturating_sub(elapsed);
            (left <= deadline_warning_window(secs)).then_some(left)
        });
        if let Some(limit) = state
            .wrap_up_remaining
            .and(self.config.wrap_up_max_output_tokens)
            .filter(|&n| n > 0)
        {
            state.base_model.max_output_tokens = state.base_model.max_output_tokens.min(limit);
            state.model.max_output_tokens = state.model.max_output_tokens.min(limit);
        }
        options.clone_from(&state.model);
        let final_est_input = if compacted_now {
            self.fixed
                .saturating_add(state.last_est_history.unwrap_or(0))
        } else {
            calibrated_input.unwrap_or_else(|| {
                self.fixed
                    .saturating_add(state.last_est_history.unwrap_or(0))
            })
        };
        let (fitted_out, was_lowered) = octos_llm::fit_output_cap(
            self.config.context_window,
            final_est_input,
            options.max_output_tokens,
        );
        options.max_output_tokens = fitted_out;
        state.output_cap_was_lowered = was_lowered;
        if let Some(pinned) = state.pinned_effort {
            options.effort = Some(pinned);
        }
        if std::mem::take(&mut state.loop_nudge_temp) {
            options.temperature = Some(options.temperature.unwrap_or(0.0).max(0.7));
        }
        options.semantic_boundaries =
            context::classify_semantic_boundaries(self.system, history, &state.fork_points);
        if let Some(snap_lock) = &self.parent_snapshot {
            let mut snap = snap_lock.lock().unwrap_or_else(|e| e.into_inner());
            snap.history = history.clone();
            snap.file_tracker = self
                .file_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
        }
    }

    fn on_error(&self, error: &Error, history: &mut Vec<Message>) -> Recover {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(error, Error::StreamIdle | Error::StreamAborted(_)) {
            if state.model.effort == Some(Effort::Off) {
                let code = if matches!(error, Error::StreamIdle) {
                    "stream_idle"
                } else {
                    "stream_aborted"
                };
                return Recover::Fail((code, error.to_string()));
            }
            return state.retry_as(
                self.host,
                RecoveryMode::Direct,
                "The model stream broke after partial output. Retrying with reasoning disabled.",
            );
        }
        // Bare HTTP 413 with images in history drops older images first, then all images,
        // without latching `self.vision = Some(0)` so vision remains enabled on future turns.
        if error.is_payload_too_large() && history.iter().any(context::image) {
            let dropped = context::drop_older_images(history);
            if dropped > 0 || context::drop_all_images(history) > 0 {
                return Recover::Retry;
            }
        }
        if !state.recovered_images && error.rejects_images() && history.iter().any(context::image) {
            let message = error.to_string().to_ascii_lowercase();
            state.image_limit = message
                .split_once("at most ")
                .and_then(|(_, limit)| limit.split_whitespace().next())
                .and_then(|limit| limit.parse().ok())
                .filter(|&limit| limit < state.image_limit)
                .unwrap_or(0);
            *self.vision.lock().unwrap_or_else(|e| e.into_inner()) = Some(state.image_limit);
            state.recovered_images = true;
            return Recover::Retry;
        }
        if state.context_retries < 2 && error.context_overflow() && self.budget.record_compaction()
        {
            state.context_retries += 1;
            let tokens_before = context::estimate(history);
            let target = state.budget.min(tokens_before).div_ceil(2).max(512);
            // Strip reasoning from earlier turns first, then older in-turn
            // reasoning before cutting messages; on a second overflow strip any
            // remaining reasoning and force-compact to `target`.
            let mut dropped = context::drop_reasoning(&mut history[..state.task]);
            if !dropped || context::estimate(history) > state.budget {
                dropped |= context::drop_older_reasoning(&mut history[state.task..]);
            }
            if state.context_retries >= 2 {
                dropped |= context::drop_reasoning(&mut history[state.task..]);
            }
            let need_trim =
                state.context_retries >= 2 || !dropped || context::estimate(history) > state.budget;
            let trimmed = if need_trim {
                context::compact(history, &mut state.task, target, target)
            } else {
                false
            };
            let reduced = dropped || trimmed || context::drop_reasoning(&mut history[state.task..]);
            let shortened = !reduced && context::shorten_outputs(history);
            if trimmed || shortened {
                // An unchanged-file stub is only useful while the full result is in context.
                self.file_cache.clear();
                state.history_rewritten(history);
            }
            let shrunk = reduced || shortened;
            let tokens_after = context::estimate(history);
            if shrunk && (dropped || trimmed || tokens_after < tokens_before) {
                let cap = if trimmed {
                    target
                } else {
                    tokens_after.max(target).min(state.budget)
                };
                state.overflow_budget = Some(cap);
                state.last_actual_prompt = None;
                self.host
                    .event(compacted("trim", tokens_before, history, Usage::default()));
                return Recover::Retry;
            }
            return Recover::Fail(("context_exhausted", error.to_string()));
        }
        Recover::No
    }

    fn on_reasoning_delta(&self, text: &str) -> Recover {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let started = *state
            .reasoning_started_at
            .get_or_insert_with(std::time::Instant::now);
        state.reasoning_bytes = state.reasoning_bytes.saturating_add(text.len());
        let cap_exceeded = self.config.max_reasoning_bytes_per_call.is_some_and(|cap| {
            let effective_cap = if state.model.max_output_tokens >= 1024 {
                let proportional = (state.model.max_output_tokens as usize).saturating_mul(3);
                cap.min(proportional.max(16 * 1024))
            } else {
                cap
            };
            state.reasoning_bytes >= effective_cap
        });
        let time_exceeded = self
            .config
            .max_reasoning_secs_per_call
            .is_some_and(|secs| started.elapsed() >= std::time::Duration::from_secs(secs));
        let repeated = crate::reasoning::repeating(&mut state.reasoning, text);
        if cap_exceeded || time_exceeded || repeated {
            let reason = if repeated {
                "repeating"
            } else if cap_exceeded {
                "max_reasoning_bytes"
            } else {
                "max_reasoning_secs"
            };
            self.host.event(TurnEvent::Telemetry {
                data: serde_json::json!({
                    "phase": "reasoning_stall",
                    "reason": reason,
                    "reasoning_bytes": state.reasoning_bytes,
                    "elapsed_secs": started.elapsed().as_secs(),
                }),
            });
            return state.stalled_reasoning(self.host);
        }
        Recover::No
    }

    fn on_reasoning_only(&self, reason: StopReason) -> Recover {
        // A non-periodic monologue can also exhaust the entire allowance.
        if reason == StopReason::MaxTokens {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.host.event(TurnEvent::Telemetry {
                data: serde_json::json!({
                    "phase": "reasoning_stall",
                    "reason": "max_tokens_reasoning_only",
                    "reasoning_bytes": state.reasoning_bytes,
                    "elapsed_secs": state.reasoning_started_at.map(|s| s.elapsed().as_secs()),
                }),
            });
            return state.stalled_reasoning(self.host);
        }
        self.on_reply(reason, &[])
    }

    /// Other truncated replies get one more try with more room and no reasoning.
    fn on_reply(&self, reason: StopReason, calls: &[ToolCall]) -> Recover {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let [call] = calls
            && state.repeats.stalled_query(call)
        {
            return state.retry_as(
                self.host,
                RecoveryMode::Final,
                "Repeated queries returned the same result. Requesting a final answer using the results so far.",
            );
        }
        if let [call] = calls {
            let copies = state.repeats.repeated_delivery(call, self.workspace);
            if copies >= usize::from(super::stall::REPEAT_THRESHOLD) {
                return state.retry_as(
                    self.host,
                    RecoveryMode::Final,
                    "Several outputs had identical content on inspection. Summarizing the files already saved.",
                );
            }
            if copies > 0 && !state.delivery_nudged {
                // Let an intentional copy proceed on reconsideration. A changed
                // payload, failed write or failed inspection never gets here.
                state.delivery_nudged = true;
                state.pending_stall_nudge = Some(
                    "An output was already saved and read back. The proposed call changes only its destination. Reuse the existing output and finish any outstanding work. Make an identical copy only if the user requested it.".into(),
                );
                state.loop_nudge_temp = true;
                return Recover::Retry;
            }
        }
        state.delivery_nudged = false;
        if state.repeats.stalled_batch(calls) {
            state.batch_stall_count = state.batch_stall_count.saturating_add(1);
            if state.batch_stall_count >= 2 {
                return state.retry_as(
                    self.host,
                    RecoveryMode::Final,
                    "Repeated parallel read-only batches produced no new information. Requesting a final answer using the results so far.",
                );
            }
            state.pending_stall_nudge = Some(
                "[NO PROGRESS] Every tool call in your last batch repeated an already-inspected query with unchanged output. Do not repeat those reads/searches—change approach, execute a concrete edit, or answer now from the evidence already gathered."
                    .into(),
            );
            state.loop_nudge_temp = true;
            return Recover::Retry;
        } else if !calls.is_empty() {
            state.batch_stall_count = 0;
        }
        if reason != StopReason::MaxTokens
            || !(calls.is_empty() || calls.iter().any(|c| c.invalid_arguments))
        {
            if !calls.is_empty() {
                state.consecutive_empty_retries = 0;
            }
            if state.recovered_tokens {
                state.restore_model();
            }
            return Recover::No;
        }
        let (sent, next_limit) = state
            .truncated_route
            .take()
            .unwrap_or((state.model.max_output_tokens, None));
        let said = |how, model: &Options, max_output_tokens| {
            self.host.event(TurnEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off: model.effort == Some(Effort::Off),
            });
        };
        // If no model calls remain in this turn/worker budget, retrying would
        // immediately fail with `call_budget` and mask the actual truncation.
        if self.budget.calls.load(Ordering::Acquire) == 0 {
            said("stop", &state.model, sent);
            let message = "model output ran out of tokens before completing";
            return Recover::Fail(("output_truncated", message.into()));
        }
        // Split MaxTokens Case A: if `fit_output_cap` shrank `max_output_tokens`
        // because history filled most of the context window, compact first and
        // retry once with full output headroom instead of disabling effort early.
        if state.output_cap_was_lowered && !state.recovered_tokens {
            state.output_cap_was_lowered = false;
            state.force_compact_next = true;
            state.recovered_tokens = true;
            said("retry", &state.model, state.model.max_output_tokens);
            return Recover::Retry;
        }
        if state.recovered_tokens {
            said("stop", &state.model, sent);
            let message = "model output ran out of tokens after the recovery attempt";
            return Recover::Fail(("output_truncated", message.into()));
        }
        let recovery_limit = state
            .wrap_up_remaining
            .and(self.config.wrap_up_max_output_tokens)
            .filter(|&n| n > 0)
            .unwrap_or(u32::MAX);
        let model = &mut state.model;
        let cap = small_window_output_limit(self.config.context_window, self.fixed)
            .unwrap_or_else(|| {
                u32::try_from((self.config.context_window / 2).max(1024)).unwrap_or(u32::MAX)
            })
            .min(
                self.config
                    .max_output_tokens_cap
                    .filter(|&limit| limit > 0)
                    .unwrap_or(u32::MAX),
            );
        let larger = model
            .max_output_tokens
            .saturating_mul(2)
            .min(cap.min(recovery_limit))
            .max(model.max_output_tokens);
        // The provider reselects the route after compaction. Use the prediction
        // to skip ineffective retries, never to constrain a recovered primary.
        let projected = larger.min(next_limit.unwrap_or(u32::MAX));
        let can_disable_effort = model.effort.is_some_and(|e| e != Effort::Off);
        if !can_disable_effort && projected <= sent {
            said("stop", model, sent);
            let message = "model output ran out of tokens before completing";
            return Recover::Fail(("output_truncated", message.into()));
        }
        if can_disable_effort {
            // Monotonically pin effort off for the rest of this turn so KV
            // prefixes never thrash between reasoning and non-reasoning modes.
            state.recovery_mode = RecoveryMode::Direct;
            state.pinned_effort = Some(Effort::Off);
            model.effort = Some(Effort::Off);
        }
        model.max_output_tokens = larger;
        said("retry", model, projected);
        state.recovered_tokens = true;
        Recover::Retry
    }

    fn on_empty_reply(
        &self,
        _reason: StopReason,
        had_reasoning: bool,
        remaining_calls: usize,
    ) -> Option<String> {
        if remaining_calls == 0 {
            return None;
        }
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.consecutive_empty_retries >= MAX_CONSECUTIVE_EMPTY_RETRIES
            || state.total_empty_retries >= MAX_TOTAL_EMPTY_RETRIES
        {
            return None;
        }
        state.consecutive_empty_retries += 1;
        state.total_empty_retries += 1;
        Some(if had_reasoning {
            "Your previous reply contained only internal reasoning and no visible response or tool call. Either invoke the next required tool or provide your concise final answer directly.".into()
        } else {
            "Your previous reply was empty. Either invoke the next required tool or provide your concise final answer directly.".into()
        })
    }

    fn on_answer(&self, text: &str, tools_run: usize) -> Option<String> {
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.consecutive_empty_retries = 0;
        if state.nudged_plan_only || tools_run > 0 || !looks_like_unexecuted_plan(text) {
            return None;
        }
        state.nudged_plan_only = true;
        Some("Proceed to execute your plan using the available tools instead of stopping after describing it. If no tool is needed, give the final answer directly.".into())
    }

    fn intercept(&self, call: &ToolCall) -> Option<Output> {
        if call.name == "exec_command"
            && let Some(cmd) = call.arguments["cmd"]
                .as_str()
                .or_else(|| call.arguments["command"].as_str())
            && let crate::exec_policy::ExecPolicyDecision::Deny(rule) =
                self.exec_policy.evaluate(cmd)
        {
            return Some(Output::error(format!(
                "[exec_policy] command blocked by deny rule: `{rule}`"
            )));
        }
        let state = &mut *self.state.lock().unwrap_or_else(|e| e.into_inner());
        let State {
            repeats,
            stop,
            loop_nudge_temp,
            ..
        } = state;
        repeats.check(call, stop, loop_nudge_temp).map(Into::into)
    }

    fn prepare_call(&self, call: &mut ToolCall) -> Option<Output> {
        use crate::extensions::BeforeToolAction;
        for ext in self.extensions {
            match ext.before_tool_call(call) {
                BeforeToolAction::Allow => {}
                BeforeToolAction::Block(reason) => {
                    return Some(Output::error(format!(
                        "[extension:{}] {reason}",
                        ext.name()
                    )));
                }
                BeforeToolAction::Rewrite(args) if args.is_object() => call.arguments = args,
                BeforeToolAction::Rewrite(_) => {
                    return Some(Output::error(format!(
                        "[extension:{}] expected an argument object",
                        ext.name()
                    )));
                }
            }
        }
        None
    }

    fn transform_result(&self, call: &ToolCall, output: &mut Output, executed: bool) {
        for ext in self.extensions {
            ext.after_tool_result(call, output, executed);
        }
    }

    async fn permit(&self, call: &ToolCall, read_only: bool) -> bool {
        if !self.config.require_approval
            || read_only
            || matches!(
                call.name.as_str(),
                "subagent"
                    | "subagent_batch"
                    | "ask_user"
                    | "update_plan"
                    | "workflow_run"
                    | "run_code"
                    | "memory_note"
                    | "record_memory_use"
                    | "board_post"
                    | "board_task_create"
                    | "board_task_claim"
                    | "board_task_update"
                    | "peer_spawn"
                    | "peer_fork"
                    | "peer_send_input"
                    | "peer_respond"
                    | "peer_close"
                    | "peer_reopen"
                    | "goal_create"
                    | "goal_list"
                    | "goal_update"
                    | "goal_delete"
            )
        {
            return true;
        }
        if call.name == "exec_command"
            && let Some(cmd) = call.arguments["cmd"]
                .as_str()
                .or_else(|| call.arguments["command"].as_str())
        {
            match self.exec_policy.evaluate(cmd) {
                crate::exec_policy::ExecPolicyDecision::Allow(_) => return true,
                crate::exec_policy::ExecPolicyDecision::Deny(_) => return false,
                crate::exec_policy::ExecPolicyDecision::Prompt => {}
            }
        }
        match self.host.approvals() {
            Some(sink) => sink.approve(call, self.workspace).await,
            None => false,
        }
    }

    fn on_approval_denied(&self, call: &ToolCall, read_only: bool) {
        if read_only {
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.recovery_mode = RecoveryMode::Final;
            state.restore_model();
        }
        self.host.event(TurnEvent::Warning {
            message: format!(
                "Approval denied for `{}`. Returning a final answer from the information already gathered.",
                call.name
            ),
        });
    }

    fn after_tool_result(&self, call: &ToolCall, output: &Output, executed: bool) {
        if !executed {
            return;
        }
        self.file_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe_tool(call, output.is_error);
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .repeats
            .record(call, output);
    }

    fn after_batch(&self) -> Option<Failure> {
        let message = "stopped after repeated identical tool calls; change the command or approach before continuing";
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop
            .then(|| ("tool_loop", message.into()))
    }
}

fn render_extension_compact_notes(
    extensions: &[Arc<dyn crate::extensions::AgentExtension>],
    history_len: usize,
) -> String {
    let notes: Vec<String> = extensions
        .iter()
        .filter_map(|ext| ext.before_compact(history_len))
        .collect();
    if notes.is_empty() {
        return String::new();
    }
    format!(
        "<extension-notes>\n{}\n</extension-notes>",
        notes.join("\n")
    )
}

fn compacted(
    how: &'static str,
    tokens_before: usize,
    history: &[Message],
    usage: Usage,
) -> TurnEvent {
    TurnEvent::Compacted {
        how,
        usage,
        tokens_before,
        tokens_after: context::estimate(history),
        messages: history.len(),
    }
}

pub(super) fn looks_like_unexecuted_plan(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    [
        "i'll ",
        "i will ",
        "let me ",
        "next,",
        "first,",
        "let's start",
        "i'm going to ",
        "i am going to ",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

const MIN_HISTORY_BUDGET: usize = 768;
const OUTPUT_RESERVE_FLOOR: usize = 16_384;

pub(super) fn deadline_warning_window(deadline_secs: u64) -> std::time::Duration {
    let window_secs = (deadline_secs / 4).clamp(60, 240).min(deadline_secs);
    std::time::Duration::from_secs(window_secs)
}

pub(super) fn small_window_output_limit(window: usize, fixed: usize) -> Option<u32> {
    (window < 2 * OUTPUT_RESERVE_FLOOR).then(|| {
        let available = window
            .saturating_sub(fixed)
            .saturating_sub(MIN_HISTORY_BUDGET);
        available.min(window / 2).max(1) as u32
    })
}

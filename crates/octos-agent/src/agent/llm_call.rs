//! LLM call orchestration with lifecycle hooks and retry logic.

use std::time::{Duration, Instant};

use eyre::Result;
use octos_core::Message;
use octos_core::TokenUsage;
use octos_llm::{ChatConfig, ChatResponse, LlmCallPolicy, StopReason, ToolSpec};
use tracing::{debug, info, warn};

use super::prompt_cache::build_prompt_cache_context;
use super::turn_state::{LoopRetryReason, LoopTurnState};
use super::{Agent, TokenTracker};
use crate::hooks::{HookEvent, HookPayload, HookResult};
use crate::progress::ProgressEvent;

/// Accumulate one call's token counts into a running total. A macro because
/// the provider (`octos_llm`) and turn (`octos_core`) usage types share these
/// fields without sharing a type.
macro_rules! add_usage {
    ($total:expr, $usage:expr) => {{
        $total.input_tokens += $usage.input_tokens;
        $total.output_tokens += $usage.output_tokens;
        $total.reasoning_tokens += $usage.reasoning_tokens;
        $total.cache_read_tokens += $usage.cache_read_tokens;
        $total.cache_write_tokens += $usage.cache_write_tokens;
    }};
}

impl Agent {
    /// Maximum retries for transient LLM failures (empty responses, stream errors).
    const LLM_RETRY_MAX: u32 = 3;

    /// Call the LLM with before/after lifecycle hooks.
    /// Automatically retries on empty responses and retryable stream errors.
    ///
    /// `emit_progress = false` is the internal checkpoint call: it retains
    /// hooks, retries, usage attribution and provider failover, but does not
    /// stream private reflection into the user's transcript.
    ///
    /// `tracker` counts the call as open until it returns. The caller records
    /// the returned usage before its next await, so an interrupt (which stops
    /// the turn at an await) finds the tracker exact; a call cut off before
    /// it returned stays open, and the turn's total is then unknown.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_llm_with_hooks(
        &self,
        messages: &[Message],
        tools_spec: &[ToolSpec],
        config: &ChatConfig,
        iteration: u32,
        total_usage: &TokenUsage,
        turn: &mut LoopTurnState,
        emit_progress: bool,
        tracker: Option<&TokenTracker>,
    ) -> Result<(ChatResponse, bool, Option<f64>)> {
        if let Some(tracker) = tracker {
            tracker.begin_spend();
        }
        let result = self
            .call_llm_attempts(
                messages,
                tools_spec,
                config,
                iteration,
                total_usage,
                turn,
                emit_progress,
            )
            .await;
        if let Some(tracker) = tracker {
            tracker.end_spend();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_llm_attempts(
        &self,
        messages: &[Message],
        tools_spec: &[ToolSpec],
        config: &ChatConfig,
        iteration: u32,
        total_usage: &TokenUsage,
        turn: &mut LoopTurnState,
        emit_progress: bool,
        // Returns `(response, streamed, attributed_cost_usd)`. The response's
        // `usage` MERGES discarded retry attempts into the final attempt, and
        // those attempts can come from DIFFERENT provider slots (an empty
        // stream falling through to a fallback). `attributed_cost_usd` prices
        // each attempt's tokens at the provider that actually consumed them,
        // so callers must record it instead of re-pricing the merged total at
        // the winner's rate (codex #1632 P2). `None` = no attempt was priced.
    ) -> Result<(ChatResponse, bool, Option<f64>)> {
        let ctx = self.hook_ctx();
        if let Some(ref hooks) = self.hooks {
            let payload = HookPayload::before_llm(
                self.llm.model_id(),
                messages.len(),
                iteration,
                ctx.as_ref(),
            );
            let result = hooks.run(HookEvent::BeforeLlmCall, &payload).await;
            // #2329: GuardUnavailable joins Deny in the fail-closed arm —
            // a tripped breaker is not a policy decision, so log it
            // distinctly for operators, but never degrade to a silent Allow.
            let was_guard_unavailable = matches!(result, HookResult::GuardUnavailable(_));
            match result {
                HookResult::Deny(reason) | HookResult::GuardUnavailable(reason) => {
                    if was_guard_unavailable {
                        tracing::warn!(
                            "guard hook breaker tripped before llm_call; failing closed: {reason}"
                        );
                    }
                    // #2249: a typed error (not a bare `eyre::bail!`) so the
                    // loop boundary classifies the deny as policy/expected
                    // instead of internal/bug. `HookDeniedError`'s Display
                    // keeps the exact user-facing wording this bail used to
                    // produce.
                    return Err(crate::hooks::HookDeniedError { reason }.into());
                }
                _ => {}
            }
        }

        let mut provider_config = config.clone();
        let prompt_cache_epoch_id = self
            .prompt_context_manager
            .as_ref()
            .and_then(|manager| manager.prompt_cache_epoch_id())
            .or_else(|| self.prompt_cache_epoch_id.clone());
        // Session identity only: `self.llm` may be an AdaptiveRouter whose
        // `provider_name()`/`model_id()` re-run selection per call, and cache
        // affinity must not flap with it.
        provider_config.prompt_cache_context = Some(build_prompt_cache_context(
            messages,
            tools_spec,
            self.parent_session_key(),
            prompt_cache_epoch_id.as_deref(),
            self.llm.supports_semantic_checkpoint_hints(),
        ));

        let mut last_error: Option<eyre::Report> = None;
        // Track token usage from retried (discarded) attempts so cost reporting
        // reflects actual consumption, not just the final successful call.
        let mut retry_usage = TokenUsage::default();
        // Spend already attributed to DISCARDED attempts, each priced at the
        // provider slot that produced it (see the return-value doc above).
        let mut retry_spend: Option<f64> = None;

        let fail_fast = octos_llm::current_llm_call_policy() == LlmCallPolicy::FailFast;
        let retry_max = if fail_fast { 0 } else { Self::LLM_RETRY_MAX };

        // #1712: after a truncated tool call (the turn hit the output cap
        // mid-call), the NEXT attempt requests with the model's full output
        // budget so the call has room to complete — retrying the same capped
        // request would just re-truncate. Only populated on a truncation retry;
        // the happy path never clones the config.
        let mut bumped_config: Option<ChatConfig> = None;

        let price_response = |resp: &ChatResponse| {
            self.response_usage_cost(
                resp.usage.input_tokens,
                resp.usage.output_tokens,
                resp.usage.cache_read_tokens,
                resp.usage.cache_write_tokens,
                resp.provider_index,
            )
        };
        let finalize_response =
            |mut resp: ChatResponse, retry_usage: &TokenUsage, retry_spend: Option<f64>| {
                let final_cost = price_response(&resp);
                let attributed_cost = match (retry_spend, final_cost) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
                };
                add_usage!(resp.usage, retry_usage);
                self.observe_semantic_checkpoint_report(&resp, &provider_config);
                self.observe_effective_provider_route(&resp);
                (resp, attributed_cost)
            };
        let record_rejected =
            |resp: &ChatResponse, retry_usage: &mut TokenUsage, retry_spend: &mut Option<f64>| {
                if let Some(cost) = price_response(resp) {
                    *retry_spend = Some(retry_spend.unwrap_or(0.0) + cost);
                }
                add_usage!(*retry_usage, resp.usage);
            };
        let emit_retry_progress = |attempt: u32, detail: &str| {
            if emit_progress {
                self.reporter()
                    .report(ProgressEvent::StreamRetry { iteration });
                self.reporter().report(ProgressEvent::LlmStatus {
                    message: format!("Retrying ({}/{})... {detail}", attempt + 1, retry_max + 1),
                    iteration,
                });
            }
        };

        let result = async {
        for attempt in 0..=retry_max {
            let call_start = Instant::now();
            let input_bytes: usize = messages.iter().map(|m| m.content.len()).sum();
            let input_estimate = (input_bytes / 3) as u32;

            let attempt_config: &ChatConfig = bumped_config.as_ref().unwrap_or(&provider_config);
            let build_and_consume = async {
                let stream: octos_llm::ChatStream = tokio::select! {
                    biased;
                    _ = self.wait_for_steer_input() => Box::pin(futures::stream::empty()),
                    result = self.llm.chat_stream(messages, tools_spec, attempt_config) => result?,
                };
                if emit_progress {
                    self.consume_stream_with_input_estimate(stream, iteration, input_estimate)
                        .await
                } else {
                    self.consume_stream_with_input_estimate_mode(
                        stream,
                        iteration,
                        input_estimate,
                        false,
                    )
                    .await
                }
            };
            let call_result = if fail_fast {
                match tokio::time::timeout(self.config.voice_overall_deadline, build_and_consume)
                    .await
                {
                    Ok(r) => r,
                    Err(_elapsed) => Err(octos_llm::LlmError::timeout(format!(
                        "voice overall deadline exceeded after {}s",
                        self.config.voice_overall_deadline.as_secs()
                    ))
                    .into()),
                }
            } else {
                build_and_consume.await
            };

            match call_result {
                Ok((response, streamed)) => {
                    if self.steer_input_pending() || !Self::is_retriable_response(&response) {
                        let (response, attributed_cost) =
                            finalize_response(response, &retry_usage, retry_spend);

                        if let Some(ref hooks) = self.hooks {
                            let latency_ms = call_start.elapsed().as_millis() as u64;
                            let cum_in = total_usage.input_tokens + response.usage.input_tokens;
                            let cum_out = total_usage.output_tokens + response.usage.output_tokens;
                            let response_cost = attributed_cost;
                            let session_cost = match attributed_cost {
                                Some(cost) => Some(turn.spend_usd() + cost),
                                None => turn.priced_spend(),
                            };
                            let payload = HookPayload::after_llm(
                                self.llm.model_id(),
                                iteration,
                                &format!("{:?}", response.stop_reason),
                                !response.tool_calls.is_empty(),
                                response.usage.input_tokens,
                                response.usage.output_tokens,
                                self.llm.provider_name(),
                                latency_ms,
                                cum_in,
                                cum_out,
                                session_cost,
                                response_cost,
                                ctx.as_ref(),
                            );
                            let _ = hooks.run(HookEvent::AfterLlmCall, &payload).await;
                        }
                        return Ok((response, streamed, attributed_cost));
                    }

                    record_rejected(&response, &mut retry_usage, &mut retry_spend);

                    if attempt == retry_max {
                        let reason = if response.stop_reason == StopReason::ContentFiltered {
                            "content filtered by safety/moderation"
                        } else {
                            "empty response (no content or tool_calls)"
                        };
                        turn.record_retry(LoopRetryReason::ProviderFailover {
                            reason: format!("streaming retries exhausted: {reason}"),
                        });
                        self.llm.report_late_failure();

                        if fail_fast {
                            return Err(eyre::eyre!(
                                "LLM returned empty response after {} retries: {}",
                                retry_max + 1,
                                reason
                            ));
                        }

                        warn!(
                            attempts = Self::LLM_RETRY_MAX + 1,
                            reason, "streaming retries exhausted, trying non-streaming fallback"
                        );
                        let fallback_config = bumped_config
                            .clone()
                            .unwrap_or_else(|| provider_config.clone());
                        if let Some(resp) = self
                            .run_non_streaming_fallback(
                                messages,
                                tools_spec,
                                fallback_config,
                                iteration,
                                &mut retry_usage,
                                &mut retry_spend,
                            )
                            .await?
                        {
                            info!("non-streaming fallback succeeded");
                            let (resp, attributed_cost) =
                                finalize_response(resp, &retry_usage, retry_spend);
                            return Ok((resp, false, attributed_cost));
                        }
                        return Err(eyre::eyre!(
                            "LLM returned empty response after {} retries: {}",
                            Self::LLM_RETRY_MAX + 1,
                            reason
                        ));
                    }

                    let delay = Duration::from_secs(1 << attempt);
                    let reason = if response.stop_reason == StopReason::ContentFiltered {
                        "content filtered by safety/moderation"
                    } else {
                        "empty response (no content/tool_calls)"
                    };
                    turn.record_retry(LoopRetryReason::EmptyResponse {
                        attempt: attempt + 1,
                        reason: reason.to_string(),
                    });
                    warn!(
                        attempt = attempt + 1,
                        max = retry_max,
                        delay_s = delay.as_secs(),
                        iteration,
                        stop_reason = ?response.stop_reason,
                        reason,
                        "abnormal LLM response, retrying"
                    );
                    emit_retry_progress(attempt, reason);
                    tokio::time::sleep(delay).await;
                }
                Err(e) if octos_llm::LlmError::rate_limit_retries_exhausted(&e) => return Err(e),
                Err(e) => {
                    if attempt < retry_max && Self::is_retryable_stream_error(&e) {
                        let delay = Duration::from_secs(1 << attempt);
                        if Self::is_truncated_tool_call_error(&e) {
                            let model_max = self.llm.max_output_tokens();
                            if let Some(current) = provider_config.max_tokens.filter(|v| model_max > *v) {
                                let mut c = provider_config.clone();
                                c.max_tokens = Some(model_max);
                                warn!(
                                    from = current,
                                    to = model_max,
                                    iteration,
                                    "truncated tool call — raising output budget for retry (#1712)"
                                );
                                bumped_config = Some(c);
                            }
                        }
                        turn.record_retry(LoopRetryReason::StreamError {
                            attempt: attempt + 1,
                            error: e.to_string(),
                        });
                        warn!(
                            attempt = attempt + 1,
                            max = retry_max,
                            delay_s = delay.as_secs(),
                            error = %e,
                            iteration,
                            "retryable stream error, retrying"
                        );
                        emit_retry_progress(attempt, "stream error");
                        last_error = Some(e);
                        tokio::time::sleep(delay).await;
                    } else if attempt == retry_max {
                        turn.record_retry(LoopRetryReason::ProviderFailover {
                            reason: "stream retries exhausted".to_string(),
                        });
                        self.llm.report_late_failure();

                        if fail_fast {
                            return Err(e);
                        }

                        warn!(
                            error = %e,
                            "stream retries exhausted, trying non-streaming fallback"
                        );
                        let fallback_config = bumped_config
                            .clone()
                            .unwrap_or_else(|| provider_config.clone());
                        if let Some(resp) = self
                            .run_non_streaming_fallback(
                                messages,
                                tools_spec,
                                fallback_config,
                                iteration,
                                &mut retry_usage,
                                &mut retry_spend,
                            )
                            .await?
                        {
                            info!("non-streaming fallback succeeded after stream failures");
                            let (resp, attributed_cost) =
                                finalize_response(resp, &retry_usage, retry_spend);
                            return Ok((resp, false, attributed_cost));
                        }
                        return Err(e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| eyre::eyre!("LLM call failed after retries")))
        }
        .await;
        if result.is_err() {
            turn.record_usage(&retry_usage, None, retry_spend);
        }
        result
    }

    /// Run non-streaming `llm.chat` fallback with a single truncation budget bump.
    /// Returns `Ok(Some(resp))` on non-retriable response, `Ok(None)` if still empty/filtered.
    async fn run_non_streaming_fallback(
        &self,
        messages: &[Message],
        tools_spec: &[ToolSpec],
        mut fallback_config: ChatConfig,
        iteration: u32,
        retry_usage: &mut TokenUsage,
        retry_spend: &mut Option<f64>,
    ) -> Result<Option<ChatResponse>> {
        let mut truncation_retried = false;
        loop {
            match self.llm.chat(messages, tools_spec, &fallback_config).await {
                Ok(resp) if !Self::is_retriable_response(&resp) => return Ok(Some(resp)),
                Ok(resp) => {
                    if let Some(cost) = self.response_usage_cost(
                        resp.usage.input_tokens,
                        resp.usage.output_tokens,
                        resp.usage.cache_read_tokens,
                        resp.usage.cache_write_tokens,
                        resp.provider_index,
                    ) {
                        *retry_spend = Some(retry_spend.unwrap_or(0.0) + cost);
                    }
                    add_usage!(*retry_usage, resp.usage);
                    warn!("non-streaming fallback also returned empty response");
                    return Ok(None);
                }
                Err(err) => {
                    if !truncation_retried && Self::is_truncated_tool_call_error(&err) {
                        let model_max = self.llm.max_output_tokens();
                        if let Some(current) = fallback_config.max_tokens.filter(|v| model_max > *v)
                        {
                            fallback_config.max_tokens = Some(model_max);
                            truncation_retried = true;
                            warn!(
                                from = current,
                                to = model_max,
                                iteration,
                                "non-streaming truncated tool call — raising output budget for retry (#1712)"
                            );
                            continue;
                        }
                    }
                    return Err(err);
                }
            }
        }
    }

    fn observe_semantic_checkpoint_report(&self, response: &ChatResponse, config: &ChatConfig) {
        let Some(report) = response.usage.semantic_checkpoint.as_ref() else {
            return;
        };
        let offered = report
            .restored_boundary_id
            .as_deref()
            .is_none_or(|restored| {
                config.prompt_cache_context.as_ref().is_some_and(|context| {
                    context
                        .semantic_boundaries
                        .iter()
                        .any(|hint| hint.boundary_id == restored)
                })
            });
        if offered {
            debug!(
                provider = self.llm.provider_name(),
                model = self.llm.model_id(),
                restored_boundary_id = ?report.restored_boundary_id,
                restored_prefix_tokens = report.restored_prefix_tokens,
                re_prefill_tokens = report.re_prefill_tokens,
                "semantic checkpoint restore report"
            );
        } else {
            warn!(
                provider = self.llm.provider_name(),
                model = self.llm.model_id(),
                restored_boundary_id = ?report.restored_boundary_id,
                "provider reported a semantic checkpoint that was not offered for this exact prefix"
            );
        }
    }

    fn observe_effective_provider_route(&self, response: &ChatResponse) {
        let Some(manager) = self.prompt_context_manager.as_ref() else {
            return;
        };
        let route = self
            .llm
            .provider_metadata_for_index(response.provider_index);
        manager.observe_effective_provider_route(&route.provider, &route.model);
    }
}

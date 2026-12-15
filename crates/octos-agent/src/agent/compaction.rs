//! Prompt preparation: the caller-owned context bridge or the local compactor.

use octos_core::{Message, MessageRole};
use std::collections::{HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use tracing::{info, warn};

use super::Agent;
use crate::compaction::LocalPromptContext;
use crate::prompt_context::{PromptContextManager, PromptContextPhase, PromptContextRequest};

impl Agent {
    /// Cached reads assert that their bodies are still visible to this model
    /// context. A compaction that discards those bodies invalidates the claim,
    /// even when it emits no summary or preservation validation then fails.
    pub(super) fn invalidate_compacted_file_reads(&self) {
        if let Some(cache) = &self.file_state_cache {
            cache.clear();
        }
    }

    /// Context bridges may replace the vector on every canonical projection.
    /// Track tool bodies only while there are read claims to protect, without
    /// copying large payloads or treating an appended tail as compaction.
    pub(super) fn cached_tool_result_visibility(
        &self,
        messages: &[Message],
    ) -> Option<HashSet<u64>> {
        self.file_state_cache
            .as_ref()
            .filter(|cache| !cache.is_empty())
            .map(|_| tool_result_visibility(messages))
    }

    pub(super) fn invalidate_removed_tool_results(
        &self,
        before: Option<HashSet<u64>>,
        messages: &[Message],
    ) {
        if before.is_some_and(|before| !before.is_subset(&tool_result_visibility(messages))) {
            self.invalidate_compacted_file_reads();
        }
    }

    /// The latest compaction summary (saved as a searchable episode, #1587)
    /// and the summary calls' usage, handed out once.
    pub(super) fn take_compaction_output(&self) -> crate::compaction::CompactionOutput {
        std::mem::take(
            &mut *self
                .compaction_output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// The single prompt-preparation point before every model call. Session
    /// runtimes that own a durable context ledger attach a bridge that
    /// replaces the prompt with their canonical projection; otherwise the
    /// agent's own [`LocalPromptContext`] ages and compacts the vector.
    pub(super) fn prepare_prompt_with_context_manager(
        &self,
        messages: &mut Vec<Message>,
        phase: PromptContextPhase,
        iteration: u32,
    ) {
        // The kernel loop cannot interrupt this synchronous step from
        // outside, so there a summary call watches the turn's token itself.
        // The agent's own loop is left as it was.
        let cancel = super::kernel_tools::enabled().then_some(&self.turn_cancel);
        let local = LocalPromptContext {
            provider: &self.llm,
            runner: self.compaction_runner.as_deref(),
            summary_out: &self.compaction_output,
            cancel,
        };
        let manager: &dyn PromptContextManager = match self.prompt_context_manager.as_deref() {
            Some(bridge) => bridge,
            None => &local,
        };
        let request = PromptContextRequest {
            phase,
            iteration,
            provider_name: self.llm.provider_name().to_owned(),
            model_id: self.llm.model_id().to_owned(),
            context_window: self.llm.context_window(),
            cancel: cancel.cloned(),
        };
        let visible_tool_results = self.cached_tool_result_visibility(messages);
        match manager.prepare_prompt(request, messages) {
            Ok(report) => {
                if report.compaction_performed || phase == PromptContextPhase::Retry {
                    self.llm.drop_context_anchors();
                }
                if report.prompt_replaced || report.compaction_performed {
                    info!(
                        phase = phase.as_str(),
                        iteration,
                        prompt_replaced = report.prompt_replaced,
                        compaction_performed = report.compaction_performed,
                        messages_before = report.messages_before,
                        messages_after = report.messages_after,
                        token_estimate = ?report.token_estimate,
                        generation = ?report.generation,
                        "prompt context manager prepared model prompt"
                    );
                }
            }
            Err(error) => {
                warn!(
                    phase = phase.as_str(),
                    iteration,
                    error = %error,
                    "prompt context manager failed; using existing prompt vector"
                );
            }
        }
        // A bridge's own summary calls join the local ones for the turn.
        crate::compaction::add_token_usage(
            &mut self
                .compaction_output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .usage,
            &manager.take_compaction_usage(),
        );
        // A bridge may mutate before returning an error. Conversely,
        // prompt_replaced alone can be a no-op or append-only projection.
        self.invalidate_removed_tool_results(visible_tool_results, messages);
    }
}

fn tool_result_visibility(messages: &[Message]) -> HashSet<u64> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .map(|message| {
            let mut hasher = DefaultHasher::new();
            // Canonicalizing a provider ID preserves its paired result and
            // must not invalidate otherwise unchanged file-read knowledge.
            message
                .tool_call_id
                .as_deref()
                .map(super::message_repair::normalize_tool_call_id)
                .hash(&mut hasher);
            message.content.hash(&mut hasher);
            message.media.hash(&mut hasher);
            hasher.finish()
        })
        .collect()
}

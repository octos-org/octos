//! Bounded, evidence-backed extension of the iteration soft cap.
//!
//! A single-call mutation tool may bank progress only when its authoritative
//! success/`file_modified` result carries a readable pre-write snapshot and a
//! bounded post-write fingerprint is changed and previously unseen. Mixed
//! batches, reads, failures, no-op writes, and rollbacks do not. Two extensions
//! of the configured cap are possible; absolute iteration/wall/token limits
//! and cancellation remain independent.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use octos_llm::ChatResponse;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::AgentConfig;
use crate::tools::ToolResult;

const MAX_MUTATION_EXTENSIONS: u32 = 2;
const ABSOLUTE_WALL_FACTOR: u32 = 3;
const MAX_FINGERPRINT_BYTES: u64 = 16 * 1024 * 1024;
const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(2);
const EVIDENCE_MARKER: &str = "_octos_mutation_evidence";
type Fingerprint = Option<[u8; 32]>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IterationDecision {
    Continue,
    SoftLimit(u32),
    AbsoluteLimit(u32),
}

#[derive(Debug, Clone, Default)]
pub(super) struct ProgressBudget {
    soft_limit: u32,
    absolute_limit: u32,
    extension_chunk: u32,
    extensions_left: u32,
    unique_mutations: u64,
    mutations_at_last_extension: u64,
    seen: HashMap<PathBuf, HashSet<Fingerprint>>,
    absolute_wall: Option<Duration>,
    absolute_synthesis_used: bool,
}

impl ProgressBudget {
    pub(super) fn new(config: &AgentConfig) -> Self {
        let soft = config.max_iterations;
        Self {
            soft_limit: soft,
            absolute_limit: soft.saturating_mul(3),
            extension_chunk: soft,
            extensions_left: if soft > 0 { MAX_MUTATION_EXTENSIONS } else { 0 },
            absolute_wall: config
                .max_timeout
                .filter(|_| soft > 0)
                .map(|limit| limit.saturating_mul(ABSOLUTE_WALL_FACTOR)),
            ..Self::default()
        }
    }

    pub(super) fn mutation_progress_enabled(&self) -> bool {
        self.soft_limit > 0 && self.extensions_left > 0
    }

    pub(super) fn iteration_decision(&mut self, iteration: u32) -> IterationDecision {
        if self.soft_limit == 0 || iteration < self.soft_limit {
            return IterationDecision::Continue;
        }
        if iteration >= self.absolute_limit {
            return IterationDecision::AbsoluteLimit(self.absolute_limit);
        }
        if self.extensions_left > 0 && self.unique_mutations > self.mutations_at_last_extension {
            self.extensions_left -= 1;
            self.mutations_at_last_extension = self.unique_mutations;
            self.soft_limit = self
                .soft_limit
                .saturating_add(self.extension_chunk)
                .min(self.absolute_limit);
            return IterationDecision::Continue;
        }
        IterationDecision::SoftLimit(self.soft_limit)
    }

    pub(super) fn absolute_wall_stop(&self, elapsed: Duration) -> Option<Duration> {
        self.absolute_wall.filter(|limit| elapsed > *limit)
    }

    /// Per-turn, not part of the session-persistent generic retry state.
    pub(super) fn claim_absolute_synthesis(&mut self) -> bool {
        if self.absolute_synthesis_used {
            return false;
        }
        self.absolute_synthesis_used = true;
        true
    }

    pub(super) fn observe_mutations(&mut self, evidence: Vec<MutationEvidence>) {
        if !self.mutation_progress_enabled() {
            return;
        }
        for mutation in evidence {
            let states = self.seen.entry(mutation.path).or_default();
            let after_was_seen = states.contains(&mutation.after);
            states.insert(mutation.before);
            states.insert(mutation.after);
            if mutation.before != mutation.after && !after_was_seen {
                self.unique_mutations = self.unique_mutations.saturating_add(1);
            }
        }
    }
}

/// Internal execution side-channel. The previous-content fields are consumed
/// before the legacy metadata scrub; evidence is removed from model-facing
/// metadata by `execute_tools_with_progress` and returned out of band.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct MutationEvidence {
    id: String,
    path: PathBuf,
    before: Fingerprint,
    after: Fingerprint,
}

impl MutationEvidence {
    pub(super) async fn from_tool_result(id: &str, result: &ToolResult) -> Option<Self> {
        if !result.success {
            return None;
        }
        let path = result.file_modified.clone()?;
        let metadata = result.structured_metadata.as_ref()?;
        let created = metadata.get("file_created")?.as_bool()?;
        let before = match metadata.get("previous_content") {
            Some(serde_json::Value::String(text)) if text.len() as u64 <= MAX_FINGERPRINT_BYTES => {
                Some(Sha256::digest(text.as_bytes()).into())
            }
            Some(serde_json::Value::Null) if created => None,
            _ => return None,
        };
        let after = fingerprint(&path).await?;
        Some(Self {
            id: id.to_string(),
            path,
            before,
            after,
        })
    }

    pub(super) fn into_metadata(self) -> (String, serde_json::Value) {
        let id = self.id.clone();
        (id, serde_json::json!({ EVIDENCE_MARKER: self }))
    }

    pub(super) fn from_metadata((id, value): &(String, serde_json::Value)) -> Option<Self> {
        let evidence: Self = serde_json::from_value(value.get(EVIDENCE_MARKER)?.clone()).ok()?;
        (evidence.id == *id).then_some(evidence)
    }
}

/// No-op for reads: this helper is intentionally called only for successful
/// tool results that declared `file_modified` and a compatible pre-write view.
pub(super) fn mutation_response_eligible(response: &ChatResponse) -> bool {
    response.tool_calls.len() == 1
}

async fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let path = path.to_path_buf();
    let task = tokio::task::spawn_blocking(move || fingerprint_blocking(&path).ok());
    tokio::time::timeout(FINGERPRINT_TIMEOUT, task)
        .await
        .ok()?
        .ok()?
}

fn fingerprint_blocking(path: &Path) -> std::io::Result<Fingerprint> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Nonblocking open prevents a FIFO from hanging before fstat; nofollow
        // keeps the post-result path from becoming a symlink read primitive.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FINGERPRINT_BYTES {
        return Err(std::io::Error::other(
            "mutation evidence is not a bounded regular file",
        ));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    let mut limited = file.take(MAX_FINGERPRINT_BYTES + 1);
    loop {
        let read = limited.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if limited.limit() == 0 {
        return Err(std::io::Error::other(
            "mutation evidence grew beyond its bound",
        ));
    }
    Ok(Some(hasher.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::budget::BudgetStop;

    fn fixture() -> (ProgressBudget, PathBuf) {
        let config = AgentConfig {
            max_iterations: 2,
            max_timeout: Some(Duration::from_secs(60)),
            ..AgentConfig::default()
        };
        (ProgressBudget::new(&config), PathBuf::from("progress.txt"))
    }

    fn digest(body: &str) -> Fingerprint {
        Some(Sha256::digest(body.as_bytes()).into())
    }

    fn mutate(budget: &mut ProgressBudget, path: &Path, before: &str, after: &str, success: bool) {
        let evidence = success.then(|| MutationEvidence {
            id: "m".into(),
            path: path.to_path_buf(),
            before: digest(before),
            after: digest(after),
        });
        budget.observe_mutations(evidence.into_iter().collect());
    }

    #[test]
    fn should_extend_only_new_mutations_and_stop_at_absolute_budgets() {
        let (mut budget, path) = fixture();
        budget.observe_mutations(vec![]); // successful read: no mutation evidence
        mutate(&mut budget, &path, "a", "a", true); // no-op write
        mutate(&mut budget, &path, "a", "b", false); // failed mutation
        assert_eq!(budget.unique_mutations, 0);
        assert_eq!(
            budget.iteration_decision(2),
            IterationDecision::SoftLimit(2)
        );

        mutate(&mut budget, &path, "a", "b", true);
        assert_eq!(budget.unique_mutations, 1);
        assert_eq!(budget.iteration_decision(2), IterationDecision::Continue);
        mutate(&mut budget, &path, "b", "b", true); // repeated edit
        mutate(&mut budget, &path, "b", "a", true); // rollback
        assert_eq!(budget.unique_mutations, 1);
        assert_eq!(
            budget.iteration_decision(4),
            IterationDecision::SoftLimit(4)
        );

        mutate(&mut budget, &path, "a", "c", true);
        assert_eq!(budget.iteration_decision(4), IterationDecision::Continue);
        assert_eq!(
            budget.iteration_decision(6),
            IterationDecision::AbsoluteLimit(6)
        );
        assert_eq!(budget.absolute_wall_stop(Duration::from_secs(180)), None);
        assert_eq!(
            budget.absolute_wall_stop(Duration::from_secs(181)),
            Some(Duration::from_secs(180))
        );
    }

    #[tokio::test]
    async fn should_grant_absolute_final_synthesis_once_without_tool_history() {
        assert!(BudgetStop::AbsoluteIterations { limit: 6 }.is_absolute());
        assert!(BudgetStop::MaxTokens { used: 2, limit: 1 }.is_absolute());
        assert!(!BudgetStop::MaxIterations { limit: 2 }.is_absolute());
        assert!(!BudgetStop::Shutdown.is_absolute());
        let (mut turn, _) = fixture();
        assert!(turn.claim_absolute_synthesis());
        assert!(!turn.claim_absolute_synthesis());
        let (mut next_turn, _) = fixture();
        assert!(next_turn.claim_absolute_synthesis());

        #[cfg(unix)]
        {
            let special = ToolResult {
                success: true,
                file_modified: Some(PathBuf::from("/dev/zero")),
                structured_metadata: Some(serde_json::json!({
                    "file_created": false,
                    "previous_content": ""
                })),
                ..Default::default()
            };
            let evidence = tokio::time::timeout(
                Duration::from_millis(100),
                MutationEvidence::from_tool_result("m", &special),
            )
            .await
            .unwrap();
            assert!(evidence.is_none());
        }
    }
}

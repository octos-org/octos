//! Joint FS-State × OASP-KV checkpoints and delivery-bound verification evidence.
//!
//! Binds [`VerificationEvidence`] to an immutable [`FsStateId`] and
//! [`EnvironmentFingerprint`] so any subsequent workspace mutation or
//! environment drift automatically invalidates prior verification claims.
//! Recovery always forks from the immutable FS snapshot (FS as Source of Truth)
//! and degrades OASP KV seeding to history replay on epoch or digest mismatch.

use std::path::PathBuf;

use eyre::Result;
use octos_llm::ContextSnapshot;
use serde::{Deserialize, Serialize};

use crate::workspace_state::{FsStateId, WorkspaceDiff, WorkspaceState};

/// Non-sensitive execution environment fingerprint bound to verification evidence.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EnvironmentFingerprint {
    pub os: String,
    pub arch: String,
    pub sandbox_mode: String,
    pub label: Option<String>,
}

impl EnvironmentFingerprint {
    pub fn current(sandbox_mode: impl Into<String>) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            sandbox_mode: sandbox_mode.into(),
            label: None,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

/// Outcome of a verification check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationOutcome {
    Passed,
    Failed { exit_code: i32 },
}

/// Verification evidence bound to a specific immutable [`FsStateId`] and
/// [`EnvironmentFingerprint`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationEvidence {
    pub fs_state_id: FsStateId,
    pub environment: EnvironmentFingerprint,
    pub kind: String,
    pub outcome: VerificationOutcome,
    pub recorded_at_epoch_secs: u64,
}

impl VerificationEvidence {
    pub fn is_passed(&self) -> bool {
        matches!(self.outcome, VerificationOutcome::Passed)
    }
}

/// Result of checking whether a [`JointCheckpoint`]'s verification evidence
/// still holds for the current workspace and target environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryVerificationStatus {
    /// Workspace matches the checkpoint snapshot and at least one passing
    /// evidence record matches the expected environment.
    Verified { evidence_count: usize },
    /// Workspace was mutated after the checkpoint; prior evidence is stale.
    StaleWorkspace { diff: WorkspaceDiff },
    /// Passing evidence exists for the snapshot, but none matches the expected
    /// execution environment.
    EnvironmentMismatch,
    /// No passing verification evidence has been recorded for this checkpoint.
    Unverified,
}

/// Reason why OASP KV seeding fell back to history replay during recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvFallbackReason {
    NoKvSnapshot,
    EngineEpochMismatch,
    SystemToolsDigestMismatch,
    HistoryLengthMismatch,
}

/// Recovery plan produced by [`JointCheckpoint::recover_into_fork`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JointRecoveryPlan {
    /// Forked FS is ready and OASP KV snapshot can be seeded directly.
    KvSeeded {
        fs_root: PathBuf,
        kv_snapshot: ContextSnapshot,
        history_len: usize,
    },
    /// Forked FS is ready; OASP KV must be reconstructed by replaying
    /// `history[..history_len]`.
    HistoryReplay {
        fs_root: PathBuf,
        history_len: usize,
        reason: KvFallbackReason,
    },
}

/// Atomic anchor binding an immutable workspace snapshot, an optional OASP KV
/// snapshot, the conversation history prefix length, and verification evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JointCheckpoint {
    pub fs_state_id: FsStateId,
    pub kv_snapshot: Option<ContextSnapshot>,
    pub history_len: usize,
    pub evidence: Vec<VerificationEvidence>,
}

impl JointCheckpoint {
    /// Capture a new joint checkpoint from the current workspace state and
    /// optional OASP KV snapshot.
    pub fn capture(
        workspace: &dyn WorkspaceState,
        kv_snapshot: Option<ContextSnapshot>,
        history_len: usize,
    ) -> Result<Self> {
        let fs_state_id = workspace.snapshot()?;
        Ok(Self {
            fs_state_id,
            kv_snapshot,
            history_len,
            evidence: Vec::new(),
        })
    }

    /// Attach verification evidence bound to this checkpoint's `fs_state_id`.
    pub fn record_verification(
        &mut self,
        kind: impl Into<String>,
        environment: EnvironmentFingerprint,
        outcome: VerificationOutcome,
        recorded_at_epoch_secs: u64,
    ) {
        self.evidence.push(VerificationEvidence {
            fs_state_id: self.fs_state_id.clone(),
            environment,
            kind: kind.into(),
            outcome,
            recorded_at_epoch_secs,
        });
    }

    /// Check whether this checkpoint has valid, non-stale verification evidence
    /// for the current workspace and expected environment.
    pub fn verify_delivery(
        &self,
        workspace: &dyn WorkspaceState,
        expected_env: &EnvironmentFingerprint,
    ) -> Result<DeliveryVerificationStatus> {
        let diff = workspace.diff(&self.fs_state_id)?;
        if !diff.is_empty() {
            return Ok(DeliveryVerificationStatus::StaleWorkspace { diff });
        }

        let passing: Vec<_> = self
            .evidence
            .iter()
            .filter(|e| e.fs_state_id == self.fs_state_id && e.is_passed())
            .collect();
        if passing.is_empty() {
            return Ok(DeliveryVerificationStatus::Unverified);
        }

        let matching_env = passing
            .iter()
            .filter(|e| &e.environment == expected_env)
            .count();
        if matching_env == 0 {
            return Ok(DeliveryVerificationStatus::EnvironmentMismatch);
        }

        Ok(DeliveryVerificationStatus::Verified {
            evidence_count: matching_env,
        })
    }

    /// Recover into an isolated forked workspace (non-destructive).
    ///
    /// FS is always the source of truth: the fork succeeds even if the OASP KV
    /// snapshot is absent or invalidated by an engine epoch or system/tools
    /// digest mismatch, in which case the returned [`JointRecoveryPlan`]
    /// instructs the caller to replay `history[..history_len]`.
    pub fn recover_into_fork(
        &self,
        workspace: &dyn WorkspaceState,
        current_engine_epoch: Option<&str>,
        current_system_tools_sha256: Option<&str>,
    ) -> Result<(Box<dyn WorkspaceState>, JointRecoveryPlan)> {
        let forked = workspace.fork(&self.fs_state_id)?;
        let fs_root = forked.root().to_path_buf();

        let plan = match &self.kv_snapshot {
            None => JointRecoveryPlan::HistoryReplay {
                fs_root,
                history_len: self.history_len,
                reason: KvFallbackReason::NoKvSnapshot,
            },
            Some(snap) if snap.known_messages != self.history_len => {
                JointRecoveryPlan::HistoryReplay {
                    fs_root,
                    history_len: self.history_len,
                    reason: KvFallbackReason::HistoryLengthMismatch,
                }
            }
            Some(snap)
                if current_engine_epoch.is_some_and(|ep| ep != snap.engine_epoch_id.as_str()) =>
            {
                JointRecoveryPlan::HistoryReplay {
                    fs_root,
                    history_len: self.history_len,
                    reason: KvFallbackReason::EngineEpochMismatch,
                }
            }
            Some(snap)
                if current_system_tools_sha256
                    .is_some_and(|d| d != snap.system_tools_sha256.as_str()) =>
            {
                JointRecoveryPlan::HistoryReplay {
                    fs_root,
                    history_len: self.history_len,
                    reason: KvFallbackReason::SystemToolsDigestMismatch,
                }
            }
            Some(snap) => JointRecoveryPlan::KvSeeded {
                fs_root,
                kv_snapshot: snap.clone(),
                history_len: self.history_len,
            },
        };

        Ok((forked, plan))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::workspace_state::LocalWorkspaceState;

    fn sample_kv_snapshot(epoch: &str, digest: &str, known_messages: usize) -> ContextSnapshot {
        ContextSnapshot {
            server_ctx_id: "srv-ctx-1".into(),
            engine_epoch_id: epoch.into(),
            known_messages,
            system_tools_sha256: digest.into(),
        }
    }

    #[test]
    fn capture_and_verify_delivery_passes_when_clean_and_env_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env = EnvironmentFingerprint::current("linux_bwrap").with_label("bookworm");
        let mut cp = JointCheckpoint::capture(&ws, None, 4).unwrap();

        assert_eq!(
            cp.verify_delivery(&ws, &env).unwrap(),
            DeliveryVerificationStatus::Unverified
        );

        cp.record_verification("unit_test", env.clone(), VerificationOutcome::Passed, 100);
        assert_eq!(
            cp.verify_delivery(&ws, &env).unwrap(),
            DeliveryVerificationStatus::Verified { evidence_count: 1 }
        );
    }

    #[test]
    fn workspace_mutation_invalidates_prior_verification_evidence() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env = EnvironmentFingerprint::current("linux_bwrap");
        let mut cp = JointCheckpoint::capture(&ws, None, 2).unwrap();
        cp.record_verification("unit_test", env.clone(), VerificationOutcome::Passed, 100);

        // Mutate workspace after verification.
        fs::write(dir.path().join("app.rs"), "v2").unwrap();

        match cp.verify_delivery(&ws, &env).unwrap() {
            DeliveryVerificationStatus::StaleWorkspace { diff } => {
                assert_eq!(diff.modified, vec![PathBuf::from("app.rs")]);
            }
            other => panic!("expected StaleWorkspace, got {other:?}"),
        }
    }

    #[test]
    fn environment_mismatch_invalidates_delivery_verification() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let dev_env = EnvironmentFingerprint::current("fallback_host");
        let prod_env = EnvironmentFingerprint::current("linux_bwrap");

        let mut cp = JointCheckpoint::capture(&ws, None, 2).unwrap();
        cp.record_verification("unit_test", dev_env, VerificationOutcome::Passed, 100);

        assert_eq!(
            cp.verify_delivery(&ws, &prod_env).unwrap(),
            DeliveryVerificationStatus::EnvironmentMismatch
        );
    }

    #[test]
    fn failed_verification_does_not_satisfy_delivery() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env = EnvironmentFingerprint::current("linux_bwrap");

        let mut cp = JointCheckpoint::capture(&ws, None, 2).unwrap();
        cp.record_verification(
            "unit_test",
            env.clone(),
            VerificationOutcome::Failed { exit_code: 1 },
            100,
        );

        assert_eq!(
            cp.verify_delivery(&ws, &env).unwrap(),
            DeliveryVerificationStatus::Unverified
        );
    }

    #[test]
    fn recover_into_fork_seeds_kv_when_epoch_and_digest_match() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let kv = sample_kv_snapshot("ep-1", "sha-abc", 6);
        let cp = JointCheckpoint::capture(&ws, Some(kv.clone()), 6).unwrap();

        // Mutate original workspace; fork must still recover the checkpoint state.
        fs::write(dir.path().join("main.rs"), "dirty").unwrap();

        let (forked, plan) = cp
            .recover_into_fork(&ws, Some("ep-1"), Some("sha-abc"))
            .unwrap();
        assert_eq!(
            fs::read_to_string(forked.root().join("main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            plan,
            JointRecoveryPlan::KvSeeded {
                fs_root: forked.root().to_path_buf(),
                kv_snapshot: kv,
                history_len: 6,
            }
        );
    }

    #[test]
    fn recover_into_fork_degrades_to_history_replay_on_epoch_or_digest_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "clean").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let kv = sample_kv_snapshot("ep-1", "sha-abc", 6);
        let cp = JointCheckpoint::capture(&ws, Some(kv), 6).unwrap();

        let (fork1, plan1) = cp
            .recover_into_fork(&ws, Some("ep-2"), Some("sha-abc"))
            .unwrap();
        assert_eq!(
            fs::read_to_string(fork1.root().join("main.rs")).unwrap(),
            "clean"
        );
        assert_eq!(
            plan1,
            JointRecoveryPlan::HistoryReplay {
                fs_root: fork1.root().to_path_buf(),
                history_len: 6,
                reason: KvFallbackReason::EngineEpochMismatch,
            }
        );

        let (fork2, plan2) = cp
            .recover_into_fork(&ws, Some("ep-1"), Some("sha-other"))
            .unwrap();
        assert_eq!(
            plan2,
            JointRecoveryPlan::HistoryReplay {
                fs_root: fork2.root().to_path_buf(),
                history_len: 6,
                reason: KvFallbackReason::SystemToolsDigestMismatch,
            }
        );
    }
}

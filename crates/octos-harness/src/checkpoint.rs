//! Joint FS-State × OASP-KV checkpoints and delivery-bound verification evidence.
//!
//! Binds [`VerificationEvidence`] to an immutable [`FsStateId`] and
//! [`EnvironmentFingerprint`] (including execution subject and environment
//! version) so any subsequent workspace mutation, environment drift, or later
//! failing check invalidates delivery verification.
//!
//! Capture is caller-quiesced (same contract as [`WorkspaceState`]) and does
//! not claim cross-subsystem atomicity. Recovery forks from the immutable FS
//! snapshot (FS as source of truth) and produces a pre-flight
//! [`JointRecoveryPlan`]—returning [`JointRecoveryPlan::KvSeedCandidate`]
//! only when all KV identity fields and history content digest are non-blank
//! and match, and failing closed to [`JointRecoveryPlan::HistoryReplay`]
//! otherwise.

use std::path::PathBuf;

use eyre::{Result, bail};
use octos_llm::ContextSnapshot;
use serde::{Deserialize, Serialize};

use crate::workspace_state::{FsStateId, WorkspaceDiff, WorkspaceState};

/// Non-sensitive execution subject and environment fingerprint bound to
/// verification evidence.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EnvironmentFingerprint {
    pub os: String,
    pub arch: String,
    pub sandbox_mode: String,
    /// Execution subject identifier (e.g. `"local_harness"`, `"edgepod_worker"`).
    pub executor: String,
    /// Environment / image / toolchain version identifier.
    pub env_version: String,
}

impl EnvironmentFingerprint {
    pub fn current(
        sandbox_mode: impl Into<String>,
        executor: impl Into<String>,
        env_version: impl Into<String>,
    ) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            sandbox_mode: sandbox_mode.into(),
            executor: executor.into(),
            env_version: env_version.into(),
        }
    }

    /// Returns `true` when all fingerprint fields are non-blank.
    pub fn is_valid(&self) -> bool {
        !self.os.trim().is_empty()
            && !self.arch.trim().is_empty()
            && !self.sandbox_mode.trim().is_empty()
            && !self.executor.trim().is_empty()
            && !self.env_version.trim().is_empty()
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
/// satisfies a required check set for the current workspace and target
/// environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryVerificationStatus {
    /// Workspace matches the checkpoint snapshot and the latest result for
    /// every required check kind in `expected_env` is [`VerificationOutcome::Passed`].
    Verified { verified_kinds: usize },
    /// Workspace was mutated after the checkpoint; prior evidence is stale.
    StaleWorkspace { diff: WorkspaceDiff },
    /// One or more required checks have a latest recorded outcome of Failed in
    /// the expected environment.
    FailedChecks { kinds: Vec<String> },
    /// One or more required checks have no evidence recorded for the expected
    /// environment (or `required_kinds` was empty).
    MissingChecks { kinds: Vec<String> },
}

/// Reason why OASP KV seeding fell back to cold history replay during recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvFallbackReason {
    NoKvSnapshot,
    MissingKvIdentity,
    EngineEpochMismatch,
    SystemToolsDigestMismatch,
    HistoryLengthMismatch,
    HistoryDigestMismatch,
}

/// Pre-flight recovery plan produced by [`JointCheckpoint::recover_into_fork`].
///
/// Note: [`JointRecoveryPlan::KvSeedCandidate`] indicates only that pre-flight
/// identity and digest checks passed; the caller must still invoke
/// `SessionControl::seed_context` and handle any runtime rejection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JointRecoveryPlan {
    /// Forked FS is ready and OASP KV snapshot passed pre-flight identity and
    /// history-digest checks for the caller to attempt `seed_context`.
    KvSeedCandidate {
        fs_root: PathBuf,
        kv_snapshot: ContextSnapshot,
        history_len: usize,
    },
    /// Forked FS is ready; OASP KV must be reconstructed by cold-replaying
    /// `history[..history_len]`.
    HistoryReplay {
        fs_root: PathBuf,
        history_len: usize,
        reason: KvFallbackReason,
    },
}

/// Caller-quiesced checkpoint binding an immutable workspace snapshot, an
/// optional OASP KV snapshot, the conversation history length and content
/// digest, and verification evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JointCheckpoint {
    pub fs_state_id: FsStateId,
    pub kv_snapshot: Option<ContextSnapshot>,
    pub history_len: usize,
    pub history_digest: String,
    pub evidence: Vec<VerificationEvidence>,
}

impl JointCheckpoint {
    /// Capture a caller-quiesced checkpoint from the current workspace state,
    /// optional OASP KV snapshot, and conversation history length + content
    /// digest.
    pub fn capture(
        workspace: &dyn WorkspaceState,
        kv_snapshot: Option<ContextSnapshot>,
        history_len: usize,
        history_digest: impl Into<String>,
    ) -> Result<Self> {
        let fs_state_id = workspace.snapshot()?;
        Ok(Self {
            fs_state_id,
            kv_snapshot,
            history_len,
            history_digest: history_digest.into(),
            evidence: Vec::new(),
        })
    }

    /// Attach verification evidence bound to this checkpoint's `fs_state_id`.
    /// Rejects blank check kinds or environment fingerprints with blank fields.
    pub fn record_verification(
        &mut self,
        kind: impl Into<String>,
        environment: EnvironmentFingerprint,
        outcome: VerificationOutcome,
        recorded_at_epoch_secs: u64,
    ) -> Result<()> {
        let kind = kind.into();
        if kind.trim().is_empty() {
            bail!("verification check kind must not be blank");
        }
        if !environment.is_valid() {
            bail!("verification environment fingerprint must not contain blank fields");
        }
        self.evidence.push(VerificationEvidence {
            fs_state_id: self.fs_state_id.clone(),
            environment,
            kind,
            outcome,
            recorded_at_epoch_secs,
        });
        Ok(())
    }

    /// Check whether this checkpoint satisfies every check in `required_kinds`
    /// for the current workspace and `expected_env`.
    ///
    /// Rejects blank `expected_env` fields or blank entries in `required_kinds`.
    /// For each required kind, only the latest recorded evidence (ordered by
    /// `(recorded_at_epoch_secs, insertion_index)`) matching `self.fs_state_id`
    /// and `expected_env` is considered, so a later failure supersedes an
    /// earlier pass.
    pub fn verify_delivery(
        &self,
        workspace: &dyn WorkspaceState,
        required_kinds: &[&str],
        expected_env: &EnvironmentFingerprint,
    ) -> Result<DeliveryVerificationStatus> {
        if !expected_env.is_valid() {
            bail!("expected environment fingerprint must not contain blank fields");
        }
        if required_kinds.iter().any(|k| k.trim().is_empty()) {
            bail!("required check kinds must not be blank");
        }

        let diff = workspace.diff(&self.fs_state_id)?;
        if !diff.is_empty() {
            return Ok(DeliveryVerificationStatus::StaleWorkspace { diff });
        }

        if required_kinds.is_empty() {
            return Ok(DeliveryVerificationStatus::MissingChecks { kinds: Vec::new() });
        }

        let mut failed_kinds = Vec::new();
        let mut missing_kinds = Vec::new();

        for &kind in required_kinds {
            let latest = self
                .evidence
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.fs_state_id == self.fs_state_id
                        && e.kind == kind
                        && &e.environment == expected_env
                })
                .max_by_key(|(idx, e)| (e.recorded_at_epoch_secs, *idx))
                .map(|(_, e)| e);

            match latest {
                Some(ev) if ev.is_passed() => {}
                Some(_) => failed_kinds.push(kind.to_string()),
                None => missing_kinds.push(kind.to_string()),
            }
        }

        if !failed_kinds.is_empty() {
            return Ok(DeliveryVerificationStatus::FailedChecks {
                kinds: failed_kinds,
            });
        }
        if !missing_kinds.is_empty() {
            return Ok(DeliveryVerificationStatus::MissingChecks {
                kinds: missing_kinds,
            });
        }

        Ok(DeliveryVerificationStatus::Verified {
            verified_kinds: required_kinds.len(),
        })
    }

    /// Recover into an isolated forked workspace (non-destructive).
    ///
    /// FS is always the source of truth: the fork succeeds even if the OASP KV
    /// snapshot is absent, incomplete, or mismatched. KV eligibility fails
    /// closed: any missing or whitespace-only identity field or history content
    /// digest mismatch degrades to [`JointRecoveryPlan::HistoryReplay`].
    pub fn recover_into_fork(
        &self,
        workspace: &dyn WorkspaceState,
        current_engine_epoch: Option<&str>,
        current_system_tools_sha256: Option<&str>,
        current_history_digest: Option<&str>,
    ) -> Result<(Box<dyn WorkspaceState>, JointRecoveryPlan)> {
        let forked = workspace.fork(&self.fs_state_id)?;
        let fs_root = forked.root().to_path_buf();

        let plan = match &self.kv_snapshot {
            None => JointRecoveryPlan::HistoryReplay {
                fs_root,
                history_len: self.history_len,
                reason: KvFallbackReason::NoKvSnapshot,
            },
            Some(snap) => {
                let (Some(cur_epoch), Some(cur_sys_digest), Some(cur_hist_digest)) = (
                    current_engine_epoch.filter(|s| !s.trim().is_empty()),
                    current_system_tools_sha256.filter(|s| !s.trim().is_empty()),
                    current_history_digest.filter(|s| !s.trim().is_empty()),
                ) else {
                    return Ok((
                        forked,
                        JointRecoveryPlan::HistoryReplay {
                            fs_root,
                            history_len: self.history_len,
                            reason: KvFallbackReason::MissingKvIdentity,
                        },
                    ));
                };

                if snap.server_ctx_id.trim().is_empty()
                    || snap.engine_epoch_id.trim().is_empty()
                    || snap.system_tools_sha256.trim().is_empty()
                    || self.history_digest.trim().is_empty()
                {
                    JointRecoveryPlan::HistoryReplay {
                        fs_root,
                        history_len: self.history_len,
                        reason: KvFallbackReason::MissingKvIdentity,
                    }
                } else if snap.known_messages != self.history_len {
                    JointRecoveryPlan::HistoryReplay {
                        fs_root,
                        history_len: self.history_len,
                        reason: KvFallbackReason::HistoryLengthMismatch,
                    }
                } else if cur_hist_digest != self.history_digest {
                    JointRecoveryPlan::HistoryReplay {
                        fs_root,
                        history_len: self.history_len,
                        reason: KvFallbackReason::HistoryDigestMismatch,
                    }
                } else if cur_epoch != snap.engine_epoch_id {
                    JointRecoveryPlan::HistoryReplay {
                        fs_root,
                        history_len: self.history_len,
                        reason: KvFallbackReason::EngineEpochMismatch,
                    }
                } else if cur_sys_digest != snap.system_tools_sha256 {
                    JointRecoveryPlan::HistoryReplay {
                        fs_root,
                        history_len: self.history_len,
                        reason: KvFallbackReason::SystemToolsDigestMismatch,
                    }
                } else {
                    JointRecoveryPlan::KvSeedCandidate {
                        fs_root,
                        kv_snapshot: snap.clone(),
                        history_len: self.history_len,
                    }
                }
            }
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

    fn sample_env(sandbox: &str, executor: &str, version: &str) -> EnvironmentFingerprint {
        EnvironmentFingerprint::current(sandbox, executor, version)
    }

    #[test]
    fn capture_and_verify_delivery_requires_all_kinds_and_uses_latest_outcome() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env = sample_env("linux_bwrap", "local_harness", "bookworm-1");
        let mut cp = JointCheckpoint::capture(&ws, None, 4, "hist-sha-1").unwrap();

        assert_eq!(
            cp.verify_delivery(&ws, &["build", "unit_test"], &env)
                .unwrap(),
            DeliveryVerificationStatus::MissingChecks {
                kinds: vec!["build".into(), "unit_test".into()]
            }
        );

        cp.record_verification("build", env.clone(), VerificationOutcome::Passed, 100)
            .unwrap();
        cp.record_verification("unit_test", env.clone(), VerificationOutcome::Passed, 101)
            .unwrap();
        assert_eq!(
            cp.verify_delivery(&ws, &["build", "unit_test"], &env)
                .unwrap(),
            DeliveryVerificationStatus::Verified { verified_kinds: 2 }
        );

        // Pass followed by Fail for the same check kind must NOT remain Verified.
        cp.record_verification(
            "unit_test",
            env.clone(),
            VerificationOutcome::Failed { exit_code: 1 },
            102,
        )
        .unwrap();
        assert_eq!(
            cp.verify_delivery(&ws, &["build", "unit_test"], &env)
                .unwrap(),
            DeliveryVerificationStatus::FailedChecks {
                kinds: vec!["unit_test".into()]
            }
        );

        // A subsequent Pass supersedes the earlier Fail.
        cp.record_verification("unit_test", env.clone(), VerificationOutcome::Passed, 103)
            .unwrap();
        assert_eq!(
            cp.verify_delivery(&ws, &["build", "unit_test"], &env)
                .unwrap(),
            DeliveryVerificationStatus::Verified { verified_kinds: 2 }
        );
    }

    #[test]
    fn workspace_mutation_invalidates_prior_verification_evidence() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env = sample_env("linux_bwrap", "local_harness", "bookworm-1");
        let mut cp = JointCheckpoint::capture(&ws, None, 2, "hist-sha-1").unwrap();
        cp.record_verification("unit_test", env.clone(), VerificationOutcome::Passed, 100)
            .unwrap();

        fs::write(dir.path().join("app.rs"), "v2").unwrap();

        match cp.verify_delivery(&ws, &["unit_test"], &env).unwrap() {
            DeliveryVerificationStatus::StaleWorkspace { diff } => {
                assert_eq!(diff.modified, vec![PathBuf::from("app.rs")]);
            }
            other => panic!("expected StaleWorkspace, got {other:?}"),
        }
    }

    #[test]
    fn executor_or_env_version_mismatch_invalidates_delivery_verification() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let env_v1 = sample_env("linux_bwrap", "local_harness", "bookworm-1");
        let env_v2 = sample_env("linux_bwrap", "local_harness", "bookworm-2");
        let env_other_exec = sample_env("linux_bwrap", "edgepod_worker", "bookworm-1");

        let mut cp = JointCheckpoint::capture(&ws, None, 2, "hist-sha-1").unwrap();
        cp.record_verification("unit_test", env_v1, VerificationOutcome::Passed, 100)
            .unwrap();

        assert_eq!(
            cp.verify_delivery(&ws, &["unit_test"], &env_v2).unwrap(),
            DeliveryVerificationStatus::MissingChecks {
                kinds: vec!["unit_test".into()]
            }
        );
        assert_eq!(
            cp.verify_delivery(&ws, &["unit_test"], &env_other_exec)
                .unwrap(),
            DeliveryVerificationStatus::MissingChecks {
                kinds: vec!["unit_test".into()]
            }
        );
    }

    #[test]
    fn blank_environment_check_kind_and_kv_identity_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("app.rs"), "v1").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let valid_env = sample_env("linux_bwrap", "local_harness", "bookworm-1");
        let blank_exec = sample_env("linux_bwrap", "   ", "bookworm-1");
        let blank_ver = sample_env("linux_bwrap", "local_harness", "\t");

        let kv_blank_ctx = ContextSnapshot {
            server_ctx_id: "   ".into(),
            engine_epoch_id: "ep-1".into(),
            known_messages: 2,
            system_tools_sha256: "sha-abc".into(),
        };
        let mut cp = JointCheckpoint::capture(&ws, Some(kv_blank_ctx), 2, "hist-sha-2").unwrap();

        assert!(
            cp.record_verification("  ", valid_env.clone(), VerificationOutcome::Passed, 100)
                .is_err()
        );
        assert!(
            cp.record_verification(
                "unit_test",
                blank_exec.clone(),
                VerificationOutcome::Passed,
                100
            )
            .is_err()
        );
        assert!(
            cp.record_verification(
                "unit_test",
                blank_ver.clone(),
                VerificationOutcome::Passed,
                100
            )
            .is_err()
        );
        assert!(cp.verify_delivery(&ws, &["  "], &valid_env).is_err());
        assert!(
            cp.verify_delivery(&ws, &["unit_test"], &blank_exec)
                .is_err()
        );
        assert!(cp.verify_delivery(&ws, &["unit_test"], &blank_ver).is_err());

        // Whitespace-only KV identity fields must fail closed to cold replay.
        let (_, plan) = cp
            .recover_into_fork(&ws, Some("ep-1"), Some("sha-abc"), Some("hist-sha-2"))
            .unwrap();
        assert!(matches!(
            plan,
            JointRecoveryPlan::HistoryReplay {
                reason: KvFallbackReason::MissingKvIdentity,
                ..
            }
        ));

        let kv_ok = sample_kv_snapshot("ep-1", "sha-abc", 2);
        let cp_ok = JointCheckpoint::capture(&ws, Some(kv_ok), 2, "hist-sha-2").unwrap();
        let (_, plan_ws) = cp_ok
            .recover_into_fork(&ws, Some("  "), Some("sha-abc"), Some("hist-sha-2"))
            .unwrap();
        assert!(matches!(
            plan_ws,
            JointRecoveryPlan::HistoryReplay {
                reason: KvFallbackReason::MissingKvIdentity,
                ..
            }
        ));
    }

    #[test]
    fn recover_into_fork_returns_kv_seed_candidate_when_all_identities_match() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let kv = sample_kv_snapshot("ep-1", "sha-abc", 6);
        let cp = JointCheckpoint::capture(&ws, Some(kv.clone()), 6, "hist-sha-6").unwrap();

        fs::write(dir.path().join("main.rs"), "dirty").unwrap();

        let (forked, plan) = cp
            .recover_into_fork(&ws, Some("ep-1"), Some("sha-abc"), Some("hist-sha-6"))
            .unwrap();
        assert_eq!(
            fs::read_to_string(forked.root().join("main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            plan,
            JointRecoveryPlan::KvSeedCandidate {
                fs_root: forked.root().to_path_buf(),
                kv_snapshot: kv,
                history_len: 6,
            }
        );
    }

    #[test]
    fn recover_into_fork_fails_closed_when_identity_missing_or_history_differs() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "clean").unwrap();

        let ws = LocalWorkspaceState::new(dir.path()).unwrap();
        let kv = sample_kv_snapshot("ep-1", "sha-abc", 6);
        let cp = JointCheckpoint::capture(&ws, Some(kv), 6, "hist-sha-6").unwrap();

        // Missing epoch/digest must force cold replay (fail-closed).
        let (fork_none, plan_none) = cp.recover_into_fork(&ws, None, None, None).unwrap();
        assert_eq!(
            fs::read_to_string(fork_none.root().join("main.rs")).unwrap(),
            "clean"
        );
        assert_eq!(
            plan_none,
            JointRecoveryPlan::HistoryReplay {
                fs_root: fork_none.root().to_path_buf(),
                history_len: 6,
                reason: KvFallbackReason::MissingKvIdentity,
            }
        );

        // Same history_len but different history content digest must force cold replay.
        let (fork_hist, plan_hist) = cp
            .recover_into_fork(&ws, Some("ep-1"), Some("sha-abc"), Some("hist-sha-OTHER"))
            .unwrap();
        assert_eq!(
            plan_hist,
            JointRecoveryPlan::HistoryReplay {
                fs_root: fork_hist.root().to_path_buf(),
                history_len: 6,
                reason: KvFallbackReason::HistoryDigestMismatch,
            }
        );

        // Epoch mismatch must force cold replay.
        let (fork_ep, plan_ep) = cp
            .recover_into_fork(&ws, Some("ep-2"), Some("sha-abc"), Some("hist-sha-6"))
            .unwrap();
        assert_eq!(
            plan_ep,
            JointRecoveryPlan::HistoryReplay {
                fs_root: fork_ep.root().to_path_buf(),
                history_len: 6,
                reason: KvFallbackReason::EngineEpochMismatch,
            }
        );
    }
}

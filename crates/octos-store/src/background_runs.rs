//! Persistence for independently supervised runs. Callers resolve and
//! authorize the session before using its opaque SessionRef as a store key.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use eyre::{Result, eyre};
use octos_ui_protocol::ui_protocol::background_runs::{
    ResumeParams, RunDelivery, RunSnapshot, RunState,
};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const RUNS: TableDefinition<(&str, u64), &str> = TableDefinition::new("background_runs_v1");
const RUN_IDS: TableDefinition<(&str, &str), u64> = TableDefinition::new("background_run_ids_v1");
const RESUMES: TableDefinition<(&str, &str, &str, &str), &str> =
    TableDefinition::new("background_run_resumes_v1");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunProducer {
    pub id: String,
    pub checkpoint_version: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProducedFile {
    pub logical_output_key: String,
    pub source: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPublication {
    pub logical_output_key: String,
    pub delivery: RunDelivery,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundRun {
    pub snapshot: RunSnapshot,
    pub producer: RunProducer,
    pub checkpoint: Option<Value>,
    pub reservation: Uuid,
    pub attempt_process: Uuid,
    pub pending_publications: Vec<PendingPublication>,
}

impl BackgroundRun {
    fn transition(&mut self, state: RunState, failure_code: Option<String>) -> Result<()> {
        self.snapshot.revision = self
            .snapshot
            .revision
            .checked_add(1)
            .ok_or_else(|| eyre!("background run revision exhausted"))?;
        self.snapshot.state = state;
        self.snapshot.failure_code = failure_code;
        Ok(())
    }
}

pub enum ResumeRun {
    Accepted(BackgroundRun),
    Replay(RunSnapshot),
    Missing,
    ReusedRequest,
    StaleRevision,
    NotRecoverable,
}

#[derive(Serialize, Deserialize)]
struct AcceptedResume {
    expected_revision: u64,
    snapshot: RunSnapshot,
}

pub enum AttemptOutcome {
    Checkpoint(Value),
    Succeeded,
    Failed(String),
    Cancelled,
}

pub struct BackgroundRuns(Database);

impl BackgroundRuns {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path)?;
        let write = db.begin_write()?;
        write.open_table(RUNS)?;
        write.open_table(RUN_IDS)?;
        write.open_table(RESUMES)?;
        write.commit()?;
        Ok(Self(db))
    }

    pub fn create(
        &self,
        session_ref: &str,
        producer: RunProducer,
        process: Uuid,
    ) -> Result<BackgroundRun> {
        let run = BackgroundRun {
            snapshot: RunSnapshot {
                session_ref: session_ref.to_owned(),
                run_id: Uuid::new_v4(),
                revision: 1,
                state: RunState::Queued,
                attempt_task_id: None,
                can_resume: false,
                failure_code: None,
                deliveries: Vec::new(),
            },
            producer,
            checkpoint: None,
            reservation: Uuid::new_v4(),
            attempt_process: process,
            pending_publications: Vec::new(),
        };
        let tx = self.0.begin_write()?;
        {
            let mut runs = tx.open_table(RUNS)?;
            let sequence = runs
                .range((session_ref, 0)..=(session_ref, u64::MAX))?
                .next_back()
                .transpose()?
                .map_or(0, |(key, _)| key.value().1)
                .checked_add(1)
                .ok_or_else(|| eyre!("background run creation sequence exhausted"))?;
            tx.open_table(RUN_IDS)?.insert(
                (session_ref, run.snapshot.run_id.to_string().as_str()),
                sequence,
            )?;
            runs.insert(
                (session_ref, sequence),
                serde_json::to_string(&run)?.as_str(),
            )?;
        }
        tx.commit()?;
        Ok(run)
    }

    pub fn read(&self, session_ref: &str, run_id: Uuid) -> Result<Option<BackgroundRun>> {
        let tx = self.0.begin_read()?;
        let index = tx.open_table(RUN_IDS)?;
        let Some(sequence) = index.get((session_ref, run_id.to_string().as_str()))? else {
            return Ok(None);
        };
        let runs = tx.open_table(RUNS)?;
        runs.get((session_ref, sequence.value()))?
            .map(|row| serde_json::from_str(row.value()).map_err(Into::into))
            .transpose()
    }

    /// A cursor is an existing opaque run ID in this session. A miss never
    /// advances a scan in a different session.
    pub fn list(
        &self,
        session_ref: &str,
        before: Option<Uuid>,
        limit: usize,
    ) -> Result<Option<Vec<BackgroundRun>>> {
        let tx = self.0.begin_read()?;
        let index = tx.open_table(RUN_IDS)?;
        let before = if let Some(cursor) = before {
            let Some(sequence) = index.get((session_ref, cursor.to_string().as_str()))? else {
                return Ok(None);
            };
            sequence.value() - 1
        } else {
            u64::MAX
        };
        let runs = tx.open_table(RUNS)?;
        let page = runs
            .range((session_ref, 0)..=(session_ref, before))?
            .rev()
            .take(limit)
            .map(|row| serde_json::from_str(row?.1.value()).map_err(Into::into))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(page))
    }

    /// The accepted snapshot and new attempt reservation commit together.
    /// Replays do not dispatch and are returned before the revision check.
    pub fn resume(
        &self,
        request: &ResumeParams,
        principal: &str,
        process: Uuid,
        executor_matches: bool,
    ) -> Result<ResumeRun> {
        let run_id = request.run_id.to_string();
        let session_ref = request.session_ref.as_str();
        let expected_revision = request.expected_revision;
        let tx = self.0.begin_write()?;
        let run = {
            let index = tx.open_table(RUN_IDS)?;
            let Some(sequence) = index.get((session_ref, run_id.as_str()))? else {
                return Ok(ResumeRun::Missing);
            };
            let mut runs = tx.open_table(RUNS)?;
            let key = (session_ref, sequence.value());
            let mut run: BackgroundRun = serde_json::from_str(
                runs.get(key)?
                    .ok_or_else(|| eyre!("background run index is inconsistent"))?
                    .value(),
            )?;
            let mut resumes = tx.open_table(RESUMES)?;
            let resume_key = (
                session_ref,
                run_id.as_str(),
                principal,
                request.request_id.as_str(),
            );
            if let Some(row) = resumes.get(resume_key)? {
                let accepted: AcceptedResume = serde_json::from_str(row.value())?;
                return Ok(if accepted.expected_revision == expected_revision {
                    ResumeRun::Replay(accepted.snapshot)
                } else {
                    ResumeRun::ReusedRequest
                });
            }
            if run.snapshot.revision != expected_revision {
                return Ok(ResumeRun::StaleRevision);
            }
            if !executor_matches
                || run.snapshot.state != RunState::Recoverable
                || run.checkpoint.is_none()
            {
                return Ok(ResumeRun::NotRecoverable);
            }

            run.transition(RunState::Queued, None)?;
            run.reservation = Uuid::new_v4();
            run.snapshot.attempt_task_id = None;
            run.attempt_process = process;
            let accepted = AcceptedResume {
                expected_revision,
                snapshot: run.snapshot.clone(),
            };
            resumes.insert(resume_key, serde_json::to_string(&accepted)?.as_str())?;
            runs.insert(key, serde_json::to_string(&run)?.as_str())?;
            run
        };
        tx.commit()?;
        Ok(ResumeRun::Accepted(run))
    }

    /// Claim the reservation before the producer can perform side effects.
    pub fn start_attempt(
        &self,
        run: &BackgroundRun,
        task_id: Uuid,
        process: Uuid,
    ) -> Result<Option<BackgroundRun>> {
        self.change_attempt(run, |current| {
            if current.snapshot.state != RunState::Queued {
                return Ok(false);
            }
            current.attempt_process = process;
            current.snapshot.attempt_task_id = Some(task_id);
            current.transition(RunState::Running, None)?;
            Ok(true)
        })
    }

    pub fn finish_attempt(
        &self,
        run: &BackgroundRun,
        outcome: AttemptOutcome,
    ) -> Result<Option<BackgroundRun>> {
        self.change_attempt(run, |current| {
            let active = current.snapshot.state == RunState::Running;
            let failed_to_start = current.snapshot.state == RunState::Queued
                && matches!(&outcome, AttemptOutcome::Failed(_));
            if !(active || failed_to_start) || !current.pending_publications.is_empty() {
                return Ok(false);
            }
            match outcome {
                AttemptOutcome::Checkpoint(checkpoint) => {
                    current.checkpoint = Some(checkpoint);
                    current.transition(RunState::Recoverable, None)?;
                }
                AttemptOutcome::Succeeded => current.transition(RunState::Succeeded, None)?,
                AttemptOutcome::Failed(code) => current.transition(RunState::Failed, Some(code))?,
                AttemptOutcome::Cancelled => current.transition(RunState::Cancelled, None)?,
            }
            Ok(true)
        })
    }

    pub fn reserve_publications(
        &self,
        run: &BackgroundRun,
        outputs: Vec<ProducedFile>,
    ) -> Result<Option<BackgroundRun>> {
        let mut keys = std::collections::HashSet::new();
        if outputs.is_empty()
            || !outputs.iter().all(|file| {
                !file.logical_output_key.is_empty() && keys.insert(file.logical_output_key.as_str())
            })
        {
            return Err(eyre!("background output keys must be nonempty and unique"));
        }
        self.change_attempt(run, |current| {
            if current.snapshot.state != RunState::Running
                || !current.pending_publications.is_empty()
            {
                return Ok(false);
            }
            current.pending_publications = outputs
                .into_iter()
                .map(|file| {
                    let delivery_id = Uuid::new_v4();
                    PendingPublication {
                        delivery: RunDelivery {
                            delivery_id,
                            download_ref: format!(
                                "bg-output/{}/{delivery_id}/{}",
                                current.snapshot.session_ref, file.display_name,
                            ),
                            display_name: file.display_name,
                        },
                        source: file.source,
                        logical_output_key: file.logical_output_key,
                    }
                })
                .collect();
            Ok(true)
        })
    }

    pub fn finish_publication(
        &self,
        run: &BackgroundRun,
        delivery_id: Uuid,
        failure_code: Option<String>,
    ) -> Result<Option<BackgroundRun>> {
        self.change_attempt(run, |current| {
            let Some(index) = current.pending_publications.iter().position(|pending| {
                current.snapshot.state == RunState::Running
                    && pending.delivery.delivery_id == delivery_id
            }) else {
                return Ok(false);
            };
            let published = current.pending_publications.remove(index);
            let state = if failure_code.is_some() {
                current.pending_publications.clear();
                RunState::Failed
            } else {
                current.snapshot.deliveries.push(published.delivery);
                if current.pending_publications.is_empty() {
                    RunState::Succeeded
                } else {
                    RunState::Running
                }
            };
            current.transition(state, failure_code)?;
            Ok(true)
        })
    }

    /// Only a checkpointed producer can reconcile a lost worker.
    pub fn recover_lost_attempt(
        &self,
        run: &BackgroundRun,
        process: Uuid,
    ) -> Result<Option<BackgroundRun>> {
        self.change_attempt(run, |current| {
            if !matches!(current.snapshot.state, RunState::Queued | RunState::Running)
                || current.attempt_process == process
                || !current.pending_publications.is_empty()
            {
                return Ok(false);
            }
            let state = if current.checkpoint.is_some() {
                RunState::Recoverable
            } else {
                RunState::Failed
            };
            current.transition(state, Some("worker_lost".to_owned()))?;
            Ok(true)
        })
    }

    fn change_attempt(
        &self,
        attempt: &BackgroundRun,
        change: impl FnOnce(&mut BackgroundRun) -> Result<bool>,
    ) -> Result<Option<BackgroundRun>> {
        let tx = self.0.begin_write()?;
        let changed = {
            let scope = attempt.snapshot.session_ref.as_str();
            let run_id = attempt.snapshot.run_id.to_string();
            let index = tx.open_table(RUN_IDS)?;
            let Some(sequence) = index.get((scope, run_id.as_str()))? else {
                return Ok(None);
            };
            let key = (scope, sequence.value());
            let mut runs = tx.open_table(RUNS)?;
            let mut run: BackgroundRun = serde_json::from_str(
                runs.get(key)?
                    .ok_or_else(|| eyre!("background run index is inconsistent"))?
                    .value(),
            )?;
            if run.reservation != attempt.reservation || !change(&mut run)? {
                return Ok(None);
            }
            runs.insert(key, serde_json::to_string(&run)?.as_str())?;
            run
        };
        tx.commit()?;
        Ok(Some(changed))
    }
}

#[derive(Default)]
pub struct RunStores(Mutex<HashMap<PathBuf, Arc<BackgroundRuns>>>);

impl RunStores {
    pub fn open(&self, dir: &Path, create: bool) -> Result<Option<Arc<BackgroundRuns>>> {
        let path = dir.join("background-runs.redb");
        let mut stores = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(store) = stores.get(&path) {
            return Ok(Some(store.clone()));
        }
        if !create && !path.try_exists()? {
            return Ok(None);
        }
        let store = Arc::new(BackgroundRuns::open(&path)?);
        stores.insert(path, store.clone());
        Ok(Some(store))
    }
}

//! A receipt-bound external operation may span multiple worker invocations.
//! An adapter supplies a private, append-only journal of validated receipts and
//! binds each worker to one operation generation. Capture the cursor when the
//! worker is admitted. A physical return is an input to reconciliation, and may
//! arrive before or after the operation's receipt. Each independent operation
//! advances on its own stream, including during fan-out.
//!
//! The host persists the return before acknowledging the worker, rechecks the
//! cursor before dispatch, and persists the chosen effect before acknowledging
//! the return. Replaying a return yields the same successor identity. External
//! systems with side effects must accept an idempotency key for the operation
//! if a process can stop before its receipt is recorded. OctoScript controls
//! workflow dependencies and joins. Retry bounds belong to the admitting adapter.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityAttempt {
    pub operation: String,
    pub attempt: u16,
    pub max_resumes: u16,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Observation {
    Pending,
    ReceiptAccepted,
    Superseded,
    /// A required input changed without an accepted transition.
    Inconsistent,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerExit {
    Returned,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Settled,
    Superseded,
    Interrupted,
    Resume(ActivityAttempt),
    Blocked(&'static str),
}

impl ActivityAttempt {
    /// This identity is independent of turn IDs, clocks and message delivery counts.
    pub fn occurrence(&self) -> String {
        if self.attempt == 0 {
            self.operation.clone()
        } else {
            format!("{}/attempt/{}", self.operation, self.attempt)
        }
    }

    pub fn resolve(&self, observed: Observation, exit: WorkerExit) -> Resolution {
        match (observed, exit) {
            (Observation::ReceiptAccepted, _) => Resolution::Settled,
            (Observation::Superseded, _) => Resolution::Superseded,
            (_, WorkerExit::Interrupted) => Resolution::Interrupted,
            (Observation::Inconsistent, _) => Resolution::Blocked("workflow evidence diverged"),
            (Observation::Pending, WorkerExit::Failed) => {
                Resolution::Blocked("worker failed before receipt")
            }
            (Observation::Pending, WorkerExit::Returned) if self.attempt < self.max_resumes => {
                Resolution::Resume(Self {
                    attempt: self.attempt + 1,
                    ..self.clone()
                })
            }
            (Observation::Pending, WorkerExit::Returned) => {
                Resolution::Blocked("receipt missing after final attempt")
            }
        }
    }
}

/// Append-only journal of domain-validated events. A cursor belongs to one
/// frozen workflow generation. Hosts bind that generation to an execution scope.
#[derive(Debug, Deserialize)]
pub struct ReceiptJournal {
    pub next: String,
    pub events: Vec<JournalReceipt>,
}

#[derive(Debug, Deserialize)]
pub struct JournalReceipt {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub previous_wait: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptCursor {
    offset: usize,
    predecessor: Option<String>,
    phase: String,
    expected_kind: String,
    adopted: bool,
}

/// An authorized domain adapter may attach to verified work that predates the journal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Awaited,
    AdoptExisting,
}

impl ReceiptCursor {
    pub fn at(
        journal: &ReceiptJournal,
        phase: &str,
        expected_kind: &str,
        admission: Admission,
    ) -> Option<Self> {
        let adopted = journal.next != phase && admission == Admission::AdoptExisting;
        (journal.next == phase || adopted).then(|| Self {
            offset: journal.events.len(),
            predecessor: journal.events.last().map(|event| event.id.clone()),
            phase: journal.next.clone(),
            adopted,
            expected_kind: expected_kind.to_owned(),
        })
    }

    pub fn observe(&self, journal: &ReceiptJournal) -> Observation {
        if journal.events.len() < self.offset
            || self
                .offset
                .checked_sub(1)
                .and_then(|p| journal.events.get(p))
                .map(|e| &e.id)
                != self.predecessor.as_ref()
        {
            return Observation::Inconsistent;
        }
        match journal.events.get(self.offset) {
            Some(event)
                if event.kind == self.expected_kind
                    && (event.previous_wait.is_none()
                        || (self.adopted && event.previous_wait.as_ref() == Some(&self.phase))) =>
            {
                Observation::ReceiptAccepted
            }
            Some(_) => Observation::Superseded,
            None if journal.next == self.phase => Observation::Pending,
            None => Observation::Inconsistent,
        }
    }
}

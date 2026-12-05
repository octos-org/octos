//! One-attempt spending decisions. Authorization belongs to the calling runtime.
use super::*;
use octos_ui_protocol::ui_protocol::{ApprovalId, TurnId};

// Kept after denial so recovery cannot admit the refused attempt. The session
// index contains only work still waiting for a decision or for dispatch.
const DECISIONS: TableDefinition<(&str, &str), &str> = TableDefinition::new("spend_decisions_v1");
const SESSION_APPROVALS: TableDefinition<(&str, &str, &str), &str> =
    TableDefinition::new("spend_session_approvals_v1");

/// Server-resolved attribution for one send and its resumable turn.
pub struct SpendOrigin<'a> {
    pub profile: &'a str,
    pub session: &'a str,
    pub job: Option<&'a str>,
    pub turn_id: Option<&'a TurnId>,
}

/// A quote for a physical send. The checkpoint identifies the runtime's
/// immutable, resumable request, without storing provider credentials here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendQuote {
    pub checkpoint: String,
    pub route: String,
    pub model: String,
    pub tariff: String,
    pub maximum_microusd: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendScope {
    Day(NaiveDate),
    Session,
    Job,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedSpend {
    pub scope: SpendScope,
    pub limit: u64,
    pub charged: u64,
    pub reserved: u64,
    pub extra: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendDecision {
    Approved { principal: String },
    Denied,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpendApproval {
    pub id: ApprovalId,
    pub attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub session: String,
    pub job: Option<String>,
    pub quote: SpendQuote,
    pub blocked: Vec<BlockedSpend>,
    profile_revision: u64,
    job_revision: u64,
    pub decision: Option<SpendDecision>,
}

#[derive(Debug)]
pub enum SpendAdmission {
    Reserved,
    AlreadyRecorded,
    Pending(Box<SpendApproval>),
    Denied,
}

fn lookup(tx: &WriteTransaction, profile: &str, attempt_id: &str) -> Result<Option<SpendApproval>> {
    let decisions = tx.open_table(DECISIONS)?;
    Ok(decisions
        .get((profile, attempt_id))?
        .map(|v| serde_json::from_str(v.value()))
        .transpose()?)
}

fn save(tx: &WriteTransaction, profile: &str, approval: &SpendApproval) -> Result<()> {
    tx.open_table(DECISIONS)?.insert(
        (profile, approval.attempt_id.as_str()),
        serde_json::to_string(approval)?.as_str(),
    )?;
    Ok(())
}

fn remove_index(tx: &WriteTransaction, profile: &str, approval: &SpendApproval) -> Result<()> {
    tx.open_table(SESSION_APPROVALS)?.remove((
        profile,
        approval.session.as_str(),
        approval.id.0.to_string().as_str(),
    ))?;
    Ok(())
}

pub(super) fn has_decision(tx: &WriteTransaction, profile: &str, attempt_id: &str) -> Result<bool> {
    Ok(tx
        .open_table(DECISIONS)?
        .get((profile, attempt_id))?
        .is_some())
}

impl PersistentUsageLedger {
    /// The runtime must obtain a current provider quote for this exact send on
    /// every invocation, including when resuming a previously approved attempt.
    /// Recheck the recorded principal's spending authority under the writer
    /// before consuming any grant that would exceed a ceiling.
    pub fn admit_or_request_spend(
        &self,
        profile: &str,
        session: &str,
        job: Option<&str>,
        attempt_id: &str,
        quote: SpendQuote,
        still_authorized: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<SpendAdmission> {
        self.admit_attributed_spend(
            SpendOrigin {
                profile,
                session,
                job,
                turn_id: None,
            },
            attempt_id,
            quote,
            still_authorized,
        )
    }

    /// Persist the originating turn alongside its first pending decision.
    /// Host-only decisions remain private to their host on reopen.
    pub fn admit_attributed_spend(
        &self,
        origin: SpendOrigin<'_>,
        attempt_id: &str,
        quote: SpendQuote,
        still_authorized: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<SpendAdmission> {
        let SpendOrigin {
            profile,
            session,
            job,
            turn_id,
        } = origin;
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let Some(attempt) = new_attempt(
            &tx,
            profile,
            session,
            job,
            attempt_id,
            quote.maximum_microusd,
        )?
        else {
            return Ok(SpendAdmission::AlreadyRecorded);
        };
        let funds = attempt.funds(&tx, profile)?;
        let blocked = funds.blocked(attempt.maximum);
        let old = lookup(&tx, profile, attempt_id)?;
        let may_send = if let Some(old) = old {
            ensure!(
                old.session == session
                    && old.turn_id.as_ref() == turn_id
                    && old.job.as_deref() == job
                    && old.quote.checkpoint == quote.checkpoint,
                "attempt belongs to another spend checkpoint"
            );
            if old.decision == Some(SpendDecision::Denied) {
                return Ok(SpendAdmission::Denied);
            }
            let covered = old.quote == quote
                && old.profile_revision == funds.profile_revision
                && old.job_revision == funds.job_revision
                && blocked.iter().all(|b| {
                    old.blocked
                        .iter()
                        .any(|prior| prior.scope == b.scope && prior.extra >= b.extra)
                });
            let fits = blocked.is_empty();
            if !fits && covered && old.decision.is_none() {
                return Ok(SpendAdmission::Pending(Box::new(old)));
            }
            remove_index(&tx, profile, &old)?;
            if fits {
                true
            } else if let Some(SpendDecision::Approved { principal }) = &old.decision {
                covered && still_authorized(principal)?
            } else {
                false
            }
        } else {
            blocked.is_empty()
        };
        if may_send {
            tx.open_table(DECISIONS)?.remove((profile, attempt_id))?;
            funds.reserve(&tx, profile, attempt_id, &attempt)?;
            tx.commit()?;
            return Ok(SpendAdmission::Reserved);
        }

        let approval = SpendApproval {
            id: ApprovalId::new(),
            attempt_id: attempt_id.into(),
            turn_id: turn_id.cloned(),
            session: session.into(),
            job: job.map(str::to_owned),
            quote,
            blocked,
            profile_revision: funds.profile_revision,
            job_revision: funds.job_revision,
            decision: None,
        };
        save(&tx, profile, &approval)?;
        tx.open_table(SESSION_APPROVALS)?.insert(
            (profile, session, approval.id.0.to_string().as_str()),
            attempt_id,
        )?;
        tx.commit()?;
        Ok(SpendAdmission::Pending(Box::new(approval)))
    }

    /// Record exactly one owner's answer. This does not release a provider send.
    /// Only admit_or_request_spend can consume it and reserve all affected axes.
    pub fn decide_spend(
        &self,
        profile: &str,
        session: &str,
        id: &ApprovalId,
        answer: SpendDecision,
    ) -> Result<()> {
        let checked = self.decide_spend_if(profile, session, id, |_| {
            Ok::<_, std::convert::Infallible>(answer)
        })?;
        match checked {
            Ok(()) => Ok(()),
            Err(never) => match never {},
        }
    }

    /// Check caller authority and any notification deadline against the
    /// exact approval under the same writer that records the answer.
    pub fn decide_spend_if<E>(
        &self,
        profile: &str,
        session: &str,
        id: &ApprovalId,
        decide: impl FnOnce(&SpendApproval) -> std::result::Result<SpendDecision, E>,
    ) -> Result<std::result::Result<(), E>> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let attempt_id = tx
            .open_table(SESSION_APPROVALS)?
            .get((profile, session, id.0.to_string().as_str()))?
            .ok_or_else(|| eyre::eyre!("unknown or expired spend approval"))?
            .value()
            .to_owned();
        let mut approval = lookup(&tx, profile, &attempt_id)?
            .ok_or_else(|| eyre::eyre!("missing spend decision"))?;
        let answer = match decide(&approval) {
            Ok(answer) => answer,
            Err(refused) => return Ok(Err(refused)),
        };
        if let Some(stored) = &approval.decision {
            ensure!(stored == &answer, "spend approval was already answered");
            return Ok(Ok(()));
        }
        if answer == SpendDecision::Denied {
            remove_index(&tx, profile, &approval)?;
        }
        approval.decision = Some(answer);
        save(&tx, profile, &approval)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    /// A cancelled turn cannot later spend an approval that was granted while
    /// its worker was offline. Admission and cancellation serialize on this DB.
    pub fn cancel_pending_spend(
        &self,
        profile: &str,
        session: &str,
        attempt_id: &str,
    ) -> Result<bool> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let Some(mut approval) = lookup(&tx, profile, attempt_id)? else {
            return Ok(false);
        };
        ensure!(
            approval.session == session,
            "spend attempt belongs to another session"
        );
        approval.decision = Some(SpendDecision::Denied);
        remove_index(&tx, profile, &approval)?;
        save(&tx, profile, &approval)?;
        tx.commit()?;
        Ok(true)
    }

    /// Outstanding decisions for reconnect or restart, including approvals not
    /// yet consumed by the worker. Denied and already-sent attempts are absent.
    pub fn session_spend_approvals(
        &self,
        profile: &str,
        session: &str,
    ) -> Result<Vec<SpendApproval>> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_read()?;
        let index = match tx.open_table(SESSION_APPROVALS) {
            Ok(index) => index,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let decisions = tx.open_table(DECISIONS)?;
        let mut out = Vec::new();
        for row in index.range((profile, session, "")..)? {
            let (key, attempt_id) = row?;
            let (p, s, _) = key.value();
            if (p, s) != (profile, session) {
                break;
            }
            let stored = decisions
                .get((profile, attempt_id.value()))?
                .ok_or_else(|| eyre::eyre!("missing spend decision"))?;
            out.push(serde_json::from_str(stored.value())?);
        }
        Ok(out)
    }
}

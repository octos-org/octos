//! Transactional accounting for priced model attempts in a profile.
//! Call from a blocking worker. The caller owns authorization, first-activation
//! draining and a provider-enforced bound for the exact physical request.

use chrono::{NaiveDate, Utc};
use eyre::{Result, ensure};
use redb::{ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};

use super::PersistentUsageLedger;

const ACTIVATIONS: TableDefinition<&str, i64> = TableDefinition::new("spend_activations_v1");
const POLICIES: TableDefinition<&str, &str> = TableDefinition::new("spend_limit_policies_v1");
const BALANCES: TableDefinition<&str, (u64, u64)> = TableDefinition::new("spend_balances_v1");
const ATTEMPTS: TableDefinition<(&str, &str), &str> = TableDefinition::new("spend_attempts_v1");
const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum SpendLimits {
    Profile {
        daily: Option<u64>,
        per_session: Option<u64>,
    },
    Job {
        lifetime: Option<u64>,
    },
}

#[derive(Serialize, Deserialize)]
struct Policy {
    revision: u64,
    limits: SpendLimits,
}

#[derive(Serialize, Deserialize)]
struct Attempt {
    session: String,
    job: Option<String>,
    day: NaiveDate,
    maximum: u64,
    charged: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reservation {
    Reserved,
    /// Includes both open holds and completed attempts. Only Reserved may send.
    AlreadyRecorded,
    InsufficientBudget,
}

impl Attempt {
    fn accounts(&self, profile: &str) -> Result<Vec<String>> {
        let mut accounts = vec![
            serde_json::to_string(&("day", profile, self.day))?,
            serde_json::to_string(&("session", profile, &self.session))?,
        ];
        if let Some(job) = &self.job {
            accounts.push(serde_json::to_string(&("job", profile, job))?);
        }
        Ok(accounts)
    }
}

fn policy(tx: &WriteTransaction, key: &str) -> Result<Option<Policy>> {
    let table = tx.open_table(POLICIES)?;
    Ok(table
        .get(key)?
        .map(|v| serde_json::from_str(v.value()))
        .transpose()?)
}

fn limits_key(profile: &str, job: Option<&str>) -> Result<String> {
    Ok(serde_json::to_string(&(profile, job))?)
}

impl PersistentUsageLedger {
    /// Replace both profile ceilings or one job ceiling. A new target starts at revision zero.
    pub fn replace_spend_limits(
        &self,
        profile: &str,
        job: Option<&str>,
        expected_revision: u64,
        limits: SpendLimits,
    ) -> Result<u64> {
        let amounts = match (job, limits) {
            (None, SpendLimits::Profile { daily, per_session }) => [daily, per_session],
            (Some(_), SpendLimits::Job { lifetime }) => [lifetime, None],
            _ => return Err(eyre::eyre!("spend limits do not match their target")),
        };
        ensure!(
            amounts.into_iter().flatten().all(|v| v <= MAX_SAFE_INTEGER),
            "spend limit exceeds the wire range"
        );
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let key = limits_key(profile, job)?;
        let revision = policy(&tx, &key)?.map_or(0, |p| p.revision);
        ensure!(revision == expected_revision, "stale spend policy revision");
        ensure!(
            revision < MAX_SAFE_INTEGER,
            "spend policy revision exhausted"
        );
        if amounts.into_iter().any(|amount| amount.is_some()) {
            let mut activations = tx.open_table(ACTIVATIONS)?;
            if activations.get(profile)?.is_none() {
                activations.insert(profile, Utc::now().timestamp_millis())?;
            }
        }
        let next = Policy {
            revision: revision + 1,
            limits,
        };
        tx.open_table(POLICIES)?
            .insert(key.as_str(), serde_json::to_string(&next)?.as_str())?;
        tx.commit()?;
        Ok(next.revision)
    }

    /// Reserve once, before I/O. All matching scopes count the same attempt,
    /// including scopes with no ceiling, so later limit edits retain their history.
    pub fn reserve_priced_attempt(
        &self,
        profile: &str,
        session: &str,
        job: Option<&str>,
        utc_day: NaiveDate,
        attempt_id: &str,
        maximum_microusd: u64,
    ) -> Result<Reservation> {
        ensure!(
            maximum_microusd <= MAX_SAFE_INTEGER,
            "spend bound exceeds the wire range"
        );
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        ensure!(
            tx.open_table(ACTIVATIONS)?.get(profile)?.is_some(),
            "missing spend accounting activation"
        );
        let attempt = Attempt {
            session: session.into(),
            job: job.map(str::to_owned),
            day: utc_day,
            maximum: maximum_microusd,
            charged: None,
        };
        {
            let mut attempts = tx.open_table(ATTEMPTS)?;
            if let Some(stored) = attempts.get((profile, attempt_id))? {
                let previous: Attempt = serde_json::from_str(stored.value())?;
                ensure!(
                    previous.session == session
                        && previous.job.as_deref() == job
                        && previous.maximum == maximum_microusd,
                    "attempt identity already used for different spend"
                );
                return Ok(Reservation::AlreadyRecorded);
            }
            let (daily, per_session) =
                match policy(&tx, &limits_key(profile, None)?)?.map(|p| p.limits) {
                    Some(SpendLimits::Profile { daily, per_session }) => (daily, per_session),
                    None => (None, None),
                    _ => return Err(eyre::eyre!("invalid profile spend policy")),
                };
            let job_limit = if let Some(id) = job {
                match policy(&tx, &limits_key(profile, Some(id))?)?.map(|p| p.limits) {
                    Some(SpendLimits::Job { lifetime }) => lifetime,
                    None => None,
                    _ => return Err(eyre::eyre!("invalid job spend policy")),
                }
            } else {
                None
            };
            let mut balances = tx.open_table(BALANCES)?;
            for (key, limit) in
                attempt
                    .accounts(profile)?
                    .into_iter()
                    .zip([daily, per_session, job_limit])
            {
                let (charged, reserved) = balances.get(key.as_str())?.map_or((0, 0), |v| v.value());
                let total = charged
                    .checked_add(reserved)
                    .and_then(|v| v.checked_add(maximum_microusd))
                    .ok_or_else(|| eyre::eyre!("spend balance overflow"))?;
                if maximum_microusd > 0 && limit.is_some_and(|cap| total > cap) {
                    return Ok(Reservation::InsufficientBudget);
                }
                balances.insert(key.as_str(), (charged, reserved + maximum_microusd))?;
            }
            attempts.insert(
                (profile, attempt_id),
                serde_json::to_string(&attempt)?.as_str(),
            )?;
        }
        tx.commit()?;
        Ok(Reservation::Reserved)
    }

    /// Reconcile only on definitive usage or a confirmed unbilled cancellation.
    /// Unknown outcomes retain the reservation, including across restart.
    pub fn settle_priced_attempt(
        &self,
        profile: &str,
        attempt_id: &str,
        charged_microusd: u64,
    ) -> Result<()> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        {
            let mut attempts = tx.open_table(ATTEMPTS)?;
            let mut attempt: Attempt = {
                let stored = attempts
                    .get((profile, attempt_id))?
                    .ok_or_else(|| eyre::eyre!("unknown spend attempt"))?;
                serde_json::from_str(stored.value())?
            };
            if let Some(charged) = attempt.charged {
                ensure!(
                    charged == charged_microusd,
                    "conflicting settlement for spend attempt"
                );
                return Ok(());
            }
            let mut balances = tx.open_table(BALANCES)?;
            for key in attempt.accounts(profile)? {
                let (charged, reserved) = balances
                    .get(key.as_str())?
                    .ok_or_else(|| eyre::eyre!("missing balance for spend attempt"))?
                    .value();
                let reserved = reserved
                    .checked_sub(attempt.maximum)
                    .ok_or_else(|| eyre::eyre!("missing funds for spend reservation"))?;
                let charged = charged
                    .checked_add(charged_microusd)
                    .ok_or_else(|| eyre::eyre!("spend balance overflow"))?;
                balances.insert(key.as_str(), (charged, reserved))?;
            }
            attempt.charged = Some(charged_microusd);
            attempts.insert(
                (profile, attempt_id),
                serde_json::to_string(&attempt)?.as_str(),
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

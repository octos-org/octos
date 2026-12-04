//! Transactional accounting for priced model attempts in a profile.
//! Call from a blocking worker. Model admission and settings share the same
//! policy, activation time and balances.

mod consent;
pub use consent::{
    BlockedSpend, SpendAdmission, SpendApproval, SpendDecision, SpendOrigin, SpendQuote, SpendScope,
};

use chrono::{DateTime, NaiveDate, Utc};
use eyre::{Result, ensure};
use redb::{ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};

use super::PersistentUsageLedger;

const ACTIVATIONS: TableDefinition<&str, i64> = TableDefinition::new("spend_activations_v1");
const POLICIES: TableDefinition<&str, &str> = TableDefinition::new("spend_limit_policies_v1");
const BALANCES: TableDefinition<&str, (u64, u64)> = TableDefinition::new("spend_balances_v1");
const ATTEMPTS: TableDefinition<(&str, &str), &str> = TableDefinition::new("spend_attempts_v1");
const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
    deployment: Option<SpendLimits>,
}

fn deployment_limits(previous: Option<&Policy>) -> SpendLimits {
    previous.map_or_else(
        || ProfileSpendLimits::default().into(),
        |p| p.deployment.unwrap_or(p.limits),
    )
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

fn new_attempt(
    tx: &WriteTransaction,
    profile: &str,
    session: &str,
    job: Option<&str>,
    attempt_id: &str,
    maximum: u64,
) -> Result<Option<Attempt>> {
    ensure!(
        maximum <= MAX_SAFE_INTEGER,
        "spend bound exceeds the wire range"
    );
    ensure!(
        tx.open_table(ACTIVATIONS)?.get(profile)?.is_some(),
        "missing spend accounting activation"
    );
    let attempts = tx.open_table(ATTEMPTS)?;
    if let Some(stored) = attempts.get((profile, attempt_id))? {
        let previous: Attempt = serde_json::from_str(stored.value())?;
        ensure!(
            previous.session == session
                && previous.job.as_deref() == job
                && previous.maximum == maximum,
            "attempt identity already used for different spend"
        );
        return Ok(None);
    }
    Ok(Some(Attempt {
        session: session.into(),
        job: job.map(str::to_owned),
        day: Utc::now().date_naive(),
        maximum,
        charged: None,
    }))
}

struct AccountFunds {
    key: String,
    scope: SpendScope,
    charged: u64,
    reserved: u64,
    limit: Option<u64>,
}

struct Funds {
    accounts: Vec<AccountFunds>,
    profile_revision: u64,
    job_revision: u64,
}

impl Attempt {
    fn funds(&self, tx: &WriteTransaction, profile: &str) -> Result<Funds> {
        let profile_policy = policy(tx, &limits_key(profile, None)?)?;
        let profile_revision = profile_policy.as_ref().map_or(0, |p| p.revision);
        let (daily, session) = match profile_policy.map(|p| p.limits) {
            Some(SpendLimits::Profile { daily, per_session }) => (daily, per_session),
            None => (None, None),
            _ => return Err(eyre::eyre!("invalid profile spend policy")),
        };
        let mut job_revision = 0;
        let mut job_limit = None;
        if let Some(id) = &self.job
            && let Some(policy) = policy(tx, &limits_key(profile, Some(id))?)?
        {
            let SpendLimits::Job { lifetime } = policy.limits else {
                return Err(eyre::eyre!("invalid job spend policy"));
            };
            job_revision = policy.revision;
            job_limit = lifetime;
        }
        let balances = tx.open_table(BALANCES)?;
        let mut accounts = Vec::new();
        for (key, (scope, limit)) in self.accounts(profile)?.into_iter().zip([
            (SpendScope::Day(self.day), daily),
            (SpendScope::Session, session),
            (SpendScope::Job, job_limit),
        ]) {
            let (charged, reserved) = balances.get(key.as_str())?.map_or((0, 0), |v| v.value());
            if self.maximum > 0 && limit.is_some() {
                ensure!(
                    !cost_unknown(tx, &key, profile, &scope)?,
                    "Unpriced spend prevents admission for this budget"
                );
            }
            accounts.push(AccountFunds {
                key,
                scope,
                charged,
                reserved,
                limit,
            });
        }
        Ok(Funds {
            accounts,
            profile_revision,
            job_revision,
        })
    }
}

impl Funds {
    fn blocked(&self, maximum: u64) -> Vec<BlockedSpend> {
        self.accounts
            .iter()
            .filter_map(|a| {
                let limit = a.limit?;
                let remaining = limit.saturating_sub(a.charged).saturating_sub(a.reserved);
                let extra = maximum.checked_sub(remaining).filter(|v| *v > 0)?;
                Some(BlockedSpend {
                    scope: a.scope.clone(),
                    limit,
                    charged: a.charged,
                    reserved: a.reserved,
                    extra,
                })
            })
            .collect()
    }

    fn reserve(
        &self,
        tx: &WriteTransaction,
        profile: &str,
        id: &str,
        attempt: &Attempt,
    ) -> Result<()> {
        let mut balances = tx.open_table(BALANCES)?;
        for a in &self.accounts {
            let new_reserved = a
                .reserved
                .checked_add(attempt.maximum)
                .ok_or_else(|| eyre::eyre!("spend balance overflow"))?;
            ensure!(
                a.charged.checked_add(new_reserved).is_some(),
                "spend balance overflow"
            );
            balances.insert(a.key.as_str(), (a.charged, new_reserved))?;
        }
        tx.open_table(ATTEMPTS)?
            .insert((profile, id), serde_json::to_string(attempt)?.as_str())?;
        Ok(())
    }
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
        self.write_spend_limits(profile, job, Some(expected_revision), limits)
    }

    /// Load the deployment's limits when the profile starts. Identical settings
    /// preserve the revision and outstanding approvals across a restart.
    pub fn configure_profile_spend(
        &self,
        profile: &str,
        daily: Option<u64>,
        per_session: Option<u64>,
    ) -> Result<u64> {
        self.write_spend_limits(
            profile,
            None,
            None,
            SpendLimits::Profile { daily, per_session },
        )
    }

    fn write_spend_limits(
        &self,
        profile: &str,
        job: Option<&str>,
        expected: Option<u64>,
        limits: SpendLimits,
    ) -> Result<u64> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let key = limits_key(profile, job)?;
        let previous = policy(&tx, &key)?;
        let revision = previous.as_ref().map_or(0, |p| p.revision);
        if let Some(expected) = expected {
            ensure!(revision == expected, "stale spend policy revision");
        } else if deployment_limits(previous.as_ref()) == limits {
            return Ok(revision);
        }
        let _activity =
            self.apply_limits(&tx, profile, job, previous, limits, expected.is_none())?;
        tx.commit()?;
        Ok(revision + 1)
    }

    /// Reserve once, before I/O. All matching scopes count the same attempt,
    /// including scopes with no ceiling, so later limit edits retain their history.
    pub fn reserve_priced_attempt(
        &self,
        profile: &str,
        session: &str,
        job: Option<&str>,
        attempt_id: &str,
        maximum_microusd: u64,
    ) -> Result<Reservation> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let Some(attempt) = new_attempt(&tx, profile, session, job, attempt_id, maximum_microusd)?
        else {
            return Ok(Reservation::AlreadyRecorded);
        };
        let funds = attempt.funds(&tx, profile)?;
        if consent::has_decision(&tx, profile, attempt_id)?
            || !funds.blocked(maximum_microusd).is_empty()
        {
            return Ok(Reservation::InsufficientBudget);
        }
        funds.reserve(&tx, profile, attempt_id, &attempt)?;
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

const UNKNOWN: TableDefinition<&str, ()> = TableDefinition::new("spend_unpriced_scopes_v1");

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSpendLimits {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub daily_microusd: Option<u64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub per_session_microusd: Option<u64>,
}

impl ProfileSpendLimits {
    pub fn valid(&self) -> bool {
        [self.daily_microusd, self.per_session_microusd]
            .into_iter()
            .flatten()
            .all(|v| v <= MAX_SAFE_INTEGER)
    }
}

impl From<ProfileSpendLimits> for SpendLimits {
    fn from(p: ProfileSpendLimits) -> Self {
        Self::Profile {
            daily: p.daily_microusd,
            per_session: p.per_session_microusd,
        }
    }
}

fn profile_limits(policy: Option<&Policy>) -> Result<ProfileSpendLimits> {
    match policy.map(|p| p.limits) {
        None => Ok(ProfileSpendLimits::default()),
        Some(SpendLimits::Profile { daily, per_session }) => Ok(ProfileSpendLimits {
            daily_microusd: daily,
            per_session_microusd: per_session,
        }),
        _ => Err(eyre::eyre!("invalid profile spend policy")),
    }
}

#[derive(Serialize)]
pub struct SpendSettings {
    pub revision: u64,
    pub limits: ProfileSpendLimits,
    pub accounting_started_at: Option<DateTime<Utc>>,
    pub balances: std::collections::BTreeMap<&'static str, SpendBalance>,
}

#[derive(Serialize)]
pub struct SpendBalance {
    #[serde(skip_serializing_if = "Option::is_none")]
    utc_date: Option<NaiveDate>,
    charged_microusd: u64,
    reserved_microusd: u64,
    cost_unknown: bool,
}

pub enum SpendSettingsUpdate {
    Denied,
    Confirmed(SpendSettings),
    Stale(SpendSettings),
}

fn cost_unknown(
    tx: &WriteTransaction,
    key: &str,
    profile: &str,
    scope: &SpendScope,
) -> Result<bool> {
    let unknown = tx.open_table(UNKNOWN)?;
    Ok(unknown.get(key)?.is_some()
        || (matches!(scope, SpendScope::Session)
            && unknown
                .get(serde_json::to_string(&("unattributed", profile))?.as_str())?
                .is_some()))
}

impl PersistentUsageLedger {
    fn spend_activity(&self) -> Result<File> {
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("spend.lock"))?)
    }

    /// Keep unmetered provider calls (including open response streams) outside
    /// the first capped send. Other serve/gateway processes use the same lock.
    pub fn unmetered_model_call(
        &self,
        profile: &str,
        session: Option<&str>,
        priced: bool,
    ) -> Result<Option<impl FnOnce() -> Result<File> + use<>>> {
        let activity = self.spend_activity()?;
        fs2::FileExt::lock_shared(&activity)?;
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        let policy = policy(&tx, &limits_key(profile, None)?)?;
        if profile_limits(policy.as_ref())? != ProfileSpendLimits::default() {
            return Ok(None);
        }
        let pending = if tx.open_table(ACTIVATIONS)?.get(profile)?.is_some() {
            if session.is_some() && priced {
                return Ok(None);
            }
            let mut unknown = tx.open_table(UNKNOWN)?;
            let day = serde_json::to_string(&("day", profile, Utc::now().date_naive()))?;
            let scope = match session {
                Some(s) => serde_json::to_string(&("session", profile, s))?,
                None => serde_json::to_string(&("unattributed", profile))?,
            };
            unknown.insert(day.as_str(), ())?;
            unknown.insert(scope.as_str(), ())?;
            drop(unknown);
            Some((tx, db))
        } else {
            None
        };
        // Only the caller about to invoke the provider commits. Dropping a
        // cancelled policy result aborts the transaction before closing its DB.
        Ok(Some(move || {
            if let Some((tx, _db)) = pending {
                tx.commit()?;
            }
            Ok(activity)
        }))
    }

    fn apply_limits(
        &self,
        tx: &WriteTransaction,
        profile: &str,
        job: Option<&str>,
        previous: Option<Policy>,
        limits: SpendLimits,
        from_deployment: bool,
    ) -> Result<Option<File>> {
        let amounts = match (job, limits) {
            (None, SpendLimits::Profile { daily, per_session }) => [daily, per_session],
            (Some(_), SpendLimits::Job { lifetime }) => [lifetime, None],
            _ => return Err(eyre::eyre!("spend limits do not match their target")),
        };
        ensure!(
            amounts
                .into_iter()
                .flatten()
                .all(|amount| amount <= MAX_SAFE_INTEGER),
            "spend limit exceeds the wire range"
        );
        let mut activity = None;
        if amounts.into_iter().any(|amount| amount.is_some()) {
            if job.is_none() && profile_limits(previous.as_ref())? == ProfileSpendLimits::default()
            {
                let file = self.spend_activity()?;
                fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
                        std::io::Error::from(std::io::ErrorKind::WouldBlock)
                    } else {
                        error
                    }
                })?;
                activity = Some(file);
            }
            let mut activations = tx.open_table(ACTIVATIONS)?;
            if activations.get(profile)?.is_none() {
                activations.insert(profile, Utc::now().timestamp_millis())?;
            }
        }
        let next = Policy {
            revision: previous.as_ref().map_or(1, |p| p.revision + 1),
            deployment: Some(if from_deployment {
                limits
            } else {
                deployment_limits(previous.as_ref())
            }),
            limits,
        };
        tx.open_table(POLICIES)?.insert(
            limits_key(profile, job)?.as_str(),
            serde_json::to_string(&next)?.as_str(),
        )?;
        Ok(activity)
    }

    pub fn profile_spend_settings(
        &self,
        profile: &str,
        session: Option<&str>,
        update: Option<(u64, ProfileSpendLimits)>,
        authorized: impl FnOnce() -> Result<bool>,
    ) -> Result<SpendSettingsUpdate> {
        let db = Self::open_database(&self.path)?;
        let tx = db.begin_write()?;
        if !authorized()? {
            return Ok(SpendSettingsUpdate::Denied);
        }
        let key = limits_key(profile, None)?;
        let previous = policy(&tx, &key)?;
        let mut revision = previous.as_ref().map_or(0, |p| p.revision);
        let mut limits = profile_limits(previous.as_ref())?;
        let mut stale = false;
        let mut activity = None;
        if let Some((expected, replacement)) = update {
            stale = expected != revision;
            if !stale {
                activity =
                    self.apply_limits(&tx, profile, None, previous, replacement.into(), false)?;
                revision += 1;
                limits = replacement;
            }
        }
        let mut balances = std::collections::BTreeMap::new();
        let start = tx.open_table(ACTIVATIONS)?.get(profile)?.map(|v| v.value());
        if start.is_some() {
            let day = Utc::now().date_naive();
            let table = tx.open_table(BALANCES)?;
            let mut balance = |name, key: String, date, scope| -> Result<()> {
                let (charged_microusd, reserved_microusd) =
                    table.get(key.as_str())?.map_or((0, 0), |v| v.value());
                balances.insert(
                    name,
                    SpendBalance {
                        utc_date: date,
                        charged_microusd,
                        reserved_microusd,
                        cost_unknown: cost_unknown(&tx, &key, profile, &scope)?,
                    },
                );
                Ok(())
            };
            balance(
                "daily",
                serde_json::to_string(&("day", profile, day))?,
                Some(day),
                SpendScope::Day(day),
            )?;
            if let Some(session) = session {
                balance(
                    "session",
                    serde_json::to_string(&("session", profile, session))?,
                    None,
                    SpendScope::Session,
                )?;
            }
        }
        let receipt = SpendSettings {
            revision,
            limits,
            accounting_started_at: start
                .map(|t| {
                    DateTime::from_timestamp_millis(t)
                        .ok_or_else(|| eyre::eyre!("invalid activation time"))
                })
                .transpose()?,
            balances,
        };
        if update.is_some() && !stale {
            tx.commit()?;
        }
        drop(activity);
        Ok(if stale {
            SpendSettingsUpdate::Stale(receipt)
        } else {
            SpendSettingsUpdate::Confirmed(receipt)
        })
    }
}

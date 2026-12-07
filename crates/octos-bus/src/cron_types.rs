//! Cron job data types.

use eyre::{WrapErr, ensure};
use serde::{Deserialize, Serialize};

/// How a cron job is scheduled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum CronSchedule {
    /// Fire once at a specific timestamp.
    At { at_ms: i64 },
    /// Fire repeatedly at a fixed interval.
    Every { every_ms: i64 },
    /// Fire on a stored cron-crate expression (Sunday=1, Saturday=7).
    /// Use [`Self::from_standard_cron`] for user input (Sunday=0/7).
    Cron { expr: String },
}

impl CronSchedule {
    /// Parse standard weekday numbers at creation, storing unambiguous names.
    /// Deserialization deliberately keeps old persisted expressions unchanged.
    pub fn from_standard_cron(expr: &str) -> eyre::Result<Self> {
        Ok(Self::Cron {
            expr: crate::cron_expression::standard_cron_expression(expr)?,
        })
    }

    /// Presentation only: never feed legacy numeric weekdays back as new input.
    pub fn for_display(&self) -> Self {
        match self {
            Self::Cron { expr } => Self::Cron {
                expr: crate::cron_expression::display_cron_expression(expr),
            },
            other => other.clone(),
        }
    }
}

/// What a cron job does when it fires.
///
/// Defaults to [`CronMode::Agent`], which is the behaviour every job had before
/// this existed: the message is pushed onto the bus as an `InboundMessage` and
/// the gateway answers it with a full model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CronMode {
    /// Hand the message to the agent and let it answer. One model turn per fire.
    #[default]
    Agent,
    /// Deliver the message text verbatim. No model, no tokens, no cost.
    ///
    /// For jobs whose whole purpose is to say a fixed thing on a schedule.
    /// A "println hello" reminder firing every 60s does not need a model to
    /// decide what "println hello" means, but before this it got one anyway —
    /// 1440 turns a day for a string the job already knew.
    Notify,
}

/// What a cron job delivers when it fires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronPayload {
    pub message: String,
    #[serde(default)]
    pub deliver: bool,
    pub channel: Option<String>,
    pub chat_id: Option<String>,
    /// Whether firing runs a model turn or just delivers `message`.
    ///
    /// `#[serde(default)]` rather than `Option`: a job written before this field
    /// existed loads as `Agent`, which is exactly what it did yesterday. No
    /// migration, and no silent behaviour change on upgrade.
    #[serde(default)]
    pub mode: CronMode,
}

/// What created a cron job.
///
/// Cron jobs are user-level objects with their own lifecycle — one you asked for
/// deliberately should outlive the conversation that created it. But a job
/// created *by* an autonomous loop is different: when the loop is deleted,
/// nothing is left that wants the job, and nothing was recording the connection,
/// so it kept firing. Six such jobs on 5s schedules once produced 55,122
/// executions and 29,490 failed deliveries in a single day, and the only way to
/// find them was to read `cron.json` by hand.
///
/// Every field is optional and skipped when empty, so this is invisible in the
/// stored JSON for jobs that have no origin to record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronOrigin {
    /// Session the creating tool call ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Autonomous loop whose turn created this job, when there was one.
    /// This is the key `loop/delete` reaps by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_id: Option<String>,
    /// Profile the creating session belonged to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
}

impl CronOrigin {
    /// True when nothing was recorded — the shape a hand-made job has.
    pub fn is_empty(&self) -> bool {
        self.session_id.is_none() && self.loop_id.is_none() && self.profile_id.is_none()
    }
}

/// Runtime state of a cron job.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CronJobState {
    pub next_run_at_ms: Option<i64>,
    pub last_run_at_ms: Option<i64>,
    pub last_status: Option<String>,
    /// Consecutive failed delivery attempts for the current occurrence.
    #[serde(default)]
    pub delivery_attempts: u32,
    /// Last queue/delivery error. Cleared when the session queue accepts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Original due time, retained across backoff and after delivery exhaustion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_fire_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_workspace: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delivery_from_mailbox: bool,
    #[serde(default)]
    pub failed_runs: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronWindow {
    pub starts_at_ms: Option<i64>,
    pub ends_at_ms: Option<i64>,
}

#[derive(Debug)]
pub struct CronWindowError;

impl std::fmt::Display for CronWindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid cron active window or no eligible next occurrence")
    }
}

impl std::error::Error for CronWindowError {}

impl CronWindow {
    pub fn validate(&self) -> eyre::Result<()> {
        if ![self.starts_at_ms, self.ends_at_ms]
            .into_iter()
            .flatten()
            .all(|ms| ms >= 0 && is_supported_cron_run_at_ms(ms))
            || matches!((self.starts_at_ms, self.ends_at_ms), (Some(a), Some(b)) if a >= b)
        {
            return Err(CronWindowError.into());
        }
        Ok(())
    }

    pub fn contains(&self, ms: i64) -> bool {
        self.starts_at_ms.is_none_or(|start| ms >= start)
            && self.ends_at_ms.is_none_or(|end| ms < end)
    }

    fn from(&self, now_ms: i64) -> i64 {
        self.starts_at_ms
            .map_or(now_ms, |start| now_ms.max(start.saturating_sub(1)))
    }
}

/// A single cron job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub window: CronWindow,
    pub schedule: CronSchedule,
    pub payload: CronPayload,
    pub state: CronJobState,
    pub created_at_ms: i64,
    pub delete_after_run: bool,
    /// IANA timezone for cron expressions (e.g. "America/Los_Angeles").
    /// If None, defaults to UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// What created this job. Empty for jobs created before this field existed
    /// and for jobs a user made directly.
    #[serde(default, skip_serializing_if = "CronOrigin::is_empty")]
    pub origin: CronOrigin,
}

impl CronJob {
    pub fn set_enabled(&mut self, enabled: bool, now_ms: i64) {
        self.revision = self.revision.saturating_add(1);
        self.enabled = enabled;
        if enabled {
            self.state.failed_runs = 0;
            self.compute_next_run(now_ms);
        } else {
            self.state.next_run_at_ms = None;
        }
    }

    /// True when this job was created by `loop_id`'s turn.
    ///
    /// Matched on the recorded id, never on `name`. Names are derived from the
    /// message text, so a job called `loop_03_hi` may have nothing to do with
    /// `loop_03` — reaping on a name would delete whatever a user happened to
    /// mention in a message.
    pub(crate) fn belongs_to_loop(&self, loop_id: &str) -> bool {
        self.origin.loop_id.as_deref() == Some(loop_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronRunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Unknown,
}

impl CronRunStatus {
    pub(crate) fn settled(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronRun {
    pub job_id: String,
    pub run_id: String,
    pub at_ms: i64,
    #[serde(default)]
    pub(crate) revision: u64,
    pub status: CronRunStatus,
    pub ended_at_ms: Option<i64>,
    pub error: Option<String>,
    pub turn_id: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    pub request: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) event_workspace: Option<std::path::PathBuf>,
    pub(crate) attempt_at_ms: i64,
    pub(crate) pending: Option<CronJob>,
}

impl CronRun {
    pub(crate) fn new(mut job: CronJob, at_ms: i64, request: Option<(String, String)>) -> Self {
        let cost_usd = (job.payload.mode == CronMode::Notify).then_some(0.0);
        let run_id = uuid::Uuid::new_v4().to_string();
        job.state.delivery_run_id = Some(run_id.clone());
        if request.is_some() {
            job.state.delivery_fire_at_ms = None;
        }
        Self {
            job_id: job.id.clone(),
            run_id,
            at_ms,
            revision: job.revision,
            status: CronRunStatus::Queued,
            ended_at_ms: None,
            error: None,
            turn_id: None,
            artifacts: Vec::new(),
            cost_usd,
            request,
            event_id: None,
            event_session: None,
            event_workspace: None,
            attempt_at_ms: at_ms,
            pending: Some(job),
        }
    }
}

/// An occurrence supplied by an authorized, server-owned event source.
pub struct CronEvent {
    pub job_id: String,
    pub id: String,
    pub profile_id: String,
    pub session_id: String,
    pub workspace: std::path::PathBuf,
    pub mailbox: bool,
    pub message: String,
}

/// Persistent store format for all cron jobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronStore {
    pub version: u32,
    pub jobs: Vec<CronJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<CronRun>,
    /// Keep event admissions invisible to Core versions without event policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<CronRun>,
}

impl Default for CronStore {
    fn default() -> Self {
        Self {
            version: 1,
            jobs: Vec::new(),
            runs: Vec::new(),
            events: Vec::new(),
        }
    }
}

fn is_cron_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_cron_name(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// Match the cron crate's lexical specifier grammar without allowing its
/// optional whitespace to turn one submitted token into multiple fields.
fn is_cron_specifier(value: &str, allow_any: bool) -> bool {
    if value == "*" || (allow_any && value == "?") || is_cron_number(value) {
        return true;
    }
    let mut range = value.split('-');
    let (Some(start), Some(end), None) = (range.next(), range.next(), range.next()) else {
        return false;
    };
    (is_cron_number(start) && is_cron_number(end)) || (is_cron_name(start) && is_cron_name(end))
}

fn is_cron_root_specifier(value: &str, allow_any: bool) -> bool {
    let mut period = value.split('/');
    let base = period.next().unwrap_or_default();
    let step = period.next();
    if period.next().is_some() {
        return false;
    }
    // A bare named point (MON) cannot have a step; named ranges can.
    let valid_base = is_cron_specifier(base, allow_any) || (step.is_none() && is_cron_name(base));
    valid_base && step.is_none_or(is_cron_number)
}

fn is_cron_field(value: &str, allow_any: bool) -> bool {
    !value.is_empty()
        && value
            .split(',')
            .all(|root| is_cron_root_specifier(root, allow_any))
}

/// Validate a newly submitted cron expression. New jobs use six fields with
/// seconds first, no explicit year, and at least one upcoming occurrence in the
/// requested timezone on or before 2099-12-31. Every whitespace token must be
/// exactly one lexical cron field; the parser must not reinterpret glued input
/// as an extra field.
/// Stored jobs keep their historical `compute_next_run`.
pub fn is_valid_cron_expression(expr: &str, timezone: Option<&str>) -> bool {
    use cron::TimeUnitSpec;

    let fields = expr.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 6
        || !fields
            .iter()
            .enumerate()
            .all(|(index, field)| is_cron_field(field, matches!(index, 3 | 5)))
    {
        return false;
    }
    let Ok(schedule) = expr.parse::<cron::Schedule>() else {
        return false;
    };
    schedule.years().is_all()
        && next_new_cron_run_at_ms(&schedule, timezone, chrono::Utc::now().timestamp_millis())
            .is_ok()
}

/// Creation-only calendar check, shared by OUP admission and persisted first runs.
/// CLI/tool optional years and field-internal spaces remain parser-supported;
/// the OUP six-field restriction stays at its input boundary.
fn next_new_cron_run_at_ms(
    schedule: &cron::Schedule,
    timezone: Option<&str>,
    now_ms: i64,
) -> eyre::Result<i64> {
    use chrono::Datelike;

    let timezone = timezone
        .unwrap_or("UTC")
        .parse::<chrono_tz::Tz>()
        .wrap_err("invalid cron timezone")?;
    let now = chrono::DateTime::from_timestamp_millis(now_ms)
        .ok_or_else(|| eyre::eyre!("invalid cron creation timestamp"))?;
    let next = schedule
        .after(&now.with_timezone(&timezone))
        .next()
        .ok_or_else(|| eyre::eyre!("cron expression has no future occurrence in {timezone}"))?;
    ensure!(
        next.year() <= 2099,
        "cron next occurrence is beyond 2099-12-31 in {timezone}"
    );
    Ok(next.timestamp_millis())
}

/// Validate a newly submitted IANA timezone without silently falling back to UTC.
pub fn is_valid_cron_timezone(timezone: &str) -> bool {
    timezone.parse::<chrono_tz::Tz>().is_ok()
}

/// Whether a run timestamp is representable and before the product's 2100 boundary.
pub fn is_supported_cron_run_at_ms(run_at_ms: i64) -> bool {
    use chrono::TimeZone;

    chrono::DateTime::from_timestamp_millis(run_at_ms).is_some()
        && chrono::Utc
            .with_ymd_and_hms(2100, 1, 1, 0, 0, 0)
            .single()
            .is_some_and(|end| run_at_ms < end.timestamp_millis())
}

/// Compute an Every deadline without overflowing or exceeding the product's
/// uniform 2099-12-31 boundary. `None` marks an unschedulable interval.
pub fn next_every_run_at_ms(base_ms: i64, every_ms: i64) -> Option<i64> {
    if every_ms <= 0 {
        return None;
    }
    let next_ms = base_ms.checked_add(every_ms)?;
    is_supported_cron_run_at_ms(next_ms).then_some(next_ms)
}

impl CronJob {
    /// Compute a new job's first run, rejecting unschedulable cron expressions
    /// before callers mutate their stores. Existing jobs retain `compute_next_run`.
    pub fn compute_first_run(&mut self, now_ms: i64) -> eyre::Result<()> {
        self.window.validate()?;
        self.state.next_run_at_ms = match &self.schedule {
            CronSchedule::Cron { expr } => {
                let schedule = expr
                    .parse::<cron::Schedule>()
                    .wrap_err("invalid cron expression")?;
                Some(next_new_cron_run_at_ms(
                    &schedule,
                    self.timezone.as_deref(),
                    self.window.from(now_ms),
                )?)
            }
            CronSchedule::Every { every_ms } => {
                next_every_run_at_ms(now_ms, *every_ms).map(|next| {
                    self.window
                        .starts_at_ms
                        .map_or(next, |start| start.max(next))
                })
            }
            CronSchedule::At { at_ms } => Some(*at_ms),
        }
        .filter(|ms| self.window.contains(*ms));
        if self.state.next_run_at_ms.is_none() {
            return Err(CronWindowError.into());
        }
        Ok(())
    }

    /// Compute the next run time based on schedule and current state.
    pub fn compute_next_run(&mut self, now_ms: i64) {
        self.state.delivery_fire_at_ms = None;
        self.state.delivery_attempts = 0;
        if !self.enabled {
            self.state.next_run_at_ms = None;
            return;
        }
        self.state.next_run_at_ms = match &self.schedule {
            CronSchedule::At { at_ms } if self.state.last_run_at_ms.is_none() => Some(*at_ms),
            CronSchedule::At { .. } => None,
            CronSchedule::Every { every_ms } => {
                let base = self.state.last_run_at_ms.unwrap_or(now_ms);
                next_every_run_at_ms(base, *every_ms).map(|next| {
                    self.window
                        .starts_at_ms
                        .map_or(next, |start| start.max(next))
                })
            }
            CronSchedule::Cron { expr } => {
                let timezone = self
                    .timezone
                    .as_deref()
                    .and_then(|name| name.parse().ok())
                    .unwrap_or(chrono_tz::UTC);
                let from = chrono::DateTime::from_timestamp_millis(self.window.from(now_ms));
                expr.parse::<cron::Schedule>().ok().and_then(|schedule| {
                    schedule
                        .after(&from?.with_timezone(&timezone))
                        .next()
                        .map(|next| next.timestamp_millis())
                })
            }
        }
        .filter(|ms| self.window.contains(*ms));
        self.disable_invalid_timestamps();
        self.expire(now_ms);
    }

    pub(crate) fn expire(&mut self, now_ms: i64) -> bool {
        if !self.enabled || !self.window.ends_at_ms.is_some_and(|end| now_ms >= end) {
            return false;
        }
        self.enabled = false;
        self.state.next_run_at_ms = None;
        true
    }

    /// Quarantine only this job when persisted timing cannot denote a UTC instant.
    /// Keep its schedule for repair; a later explicit enable recomputes the deadline.
    /// Representable overdue and legacy post-2099 schedules retain their semantics.
    pub(crate) fn disable_invalid_timestamps(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        let invalid_at = match self.schedule {
            CronSchedule::At { at_ms } => chrono::DateTime::from_timestamp_millis(at_ms).is_none(),
            _ => false,
        };
        let invalid_next = self
            .state
            .next_run_at_ms
            .is_some_and(|at_ms| chrono::DateTime::from_timestamp_millis(at_ms).is_none());
        if !invalid_at && !invalid_next {
            return false;
        }
        let reason = "invalid timestamp: repair the schedule and re-enable this job";
        tracing::warn!(job_id = %self.id, next_run_at_ms = ?self.state.next_run_at_ms,
            invalid_at, "{reason}");
        self.enabled = false;
        self.state.next_run_at_ms = None;
        self.state.last_status = Some("error".into());
        self.state.last_error = Some(reason.into());
        true
    }

    /// Returns true if this job is due to run.
    pub(crate) fn is_due(&self, now_ms: i64) -> bool {
        self.enabled
            && self
                .state
                .next_run_at_ms
                .map(|t| t <= now_ms)
                .unwrap_or(false)
    }
}

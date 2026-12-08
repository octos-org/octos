//! Wire types for the authenticated notification subscription protocol (UPCR R541523F1).
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Additive capability: `EventKind` includes remote push, PR creation, and
/// terminal PR check outcomes (`UPCR-2026-N191`).
pub const REMOTE_PR_EVENTS_FEATURE: &str = "notifications.remote_pr.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ApprovalRequested,
    TurnCompleted,
    TurnFailed,
    CronCompleted,
    CronFailed,
    RemotePushed,
    PullRequestCreated,
    PullRequestChecksPassed,
    PullRequestChecksFailed,
}

impl EventKind {
    /// The only text sent outside the runtime, apart from the authenticated link.
    pub fn summary(self) -> &'static str {
        match self {
            Self::ApprovalRequested => "Approval requested",
            Self::TurnCompleted => "Turn completed",
            Self::TurnFailed => "Turn failed",
            Self::CronCompleted => "Scheduled run completed",
            Self::CronFailed => "Scheduled run failed",
            Self::RemotePushed => "Branch pushed",
            Self::PullRequestCreated => "Pull request created",
            Self::PullRequestChecksPassed => "Pull request checks passed",
            Self::PullRequestChecksFailed => "Pull request checks failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Source {
    Session(String),
    Cron(String),
}

impl Source {
    pub fn permits(&self, event: EventKind) -> bool {
        match event {
            EventKind::ApprovalRequested => true,
            EventKind::TurnCompleted
            | EventKind::TurnFailed
            | EventKind::RemotePushed
            | EventKind::PullRequestCreated
            | EventKind::PullRequestChecksPassed
            | EventKind::PullRequestChecksFailed => matches!(self, Self::Session(_)),
            EventKind::CronCompleted | EventKind::CronFailed => matches!(self, Self::Cron(_)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub destination_id: String,
    pub events: BTreeSet<EventKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetParams {
    pub profile_id: String,
    pub source: Source,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetParams {
    pub profile_id: String,
    pub source: Source,
    pub revision: String,
    // A missing member is not an instruction to revoke. Only explicit null revokes.
    #[serde(deserialize_with = "Option::deserialize")]
    pub subscription: Option<Subscription>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveParams {
    pub event_id: uuid::Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Destination {
    pub id: String,
    pub platform: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Delivered,
    Failed,
    Unconfirmed,
    Expired,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryView {
    pub event_id: uuid::Uuid,
    pub kind: EventKind,
    pub occurred_at: DateTime<Utc>,
    pub summary: String,
    pub destination_label: String,
    pub status: DeliveryState,
    pub updated_at: DateTime<Utc>,
    pub error_code: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub open_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub revision: String,
    pub subscription: Option<Subscription>,
    pub destinations: Vec<Destination>,
    pub deliveries: Vec<DeliveryView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resolution {
    pub profile_id: String,
    pub source: Source,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub approval_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
}

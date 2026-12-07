//! Owner-visible terms of a single spend decision, in millionths of a US dollar.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalSpendScope {
    Daily { utc_date: NaiveDate },
    Session,
    Job { job_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSpendBalance {
    pub scope: ApprovalSpendScope,
    pub limit_microusd: u64,
    pub charged_microusd: u64,
    pub reserved_microusd: u64,
    pub maximum_extra_microusd: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSpendDetails {
    pub route: String,
    pub model: String,
    pub maximum_attempt_microusd: u64,
    pub blocked: Vec<ApprovalSpendBalance>,
}

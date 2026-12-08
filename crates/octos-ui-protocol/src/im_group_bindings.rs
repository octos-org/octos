//! Owner-facing workspace group binding messages for UPCR-2026-R2CD7A8C6.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FEATURE: &str = "im.group_bindings.v1";
pub const TEAM_SEATS_FEATURE: &str = "im.group_bindings.team_seats.v1";
pub const LIST: &str = "im/group_binding/list";
pub const PAIR: &str = "im/group_binding/pair";
pub const SET: &str = "im/group_binding/set";
pub const REVOKE: &str = "im/group_binding/revoke";
pub const METHODS: [&str; 4] = [LIST, PAIR, SET, REVOKE];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Telegram,
    Feishu,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    View,
    Dispatch,
}

#[derive(Deserialize, Serialize)]
pub struct Member {
    pub sender_id: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_user_id: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Group {
    pub platform: Platform,
    pub group_id: String,
    pub label: String,
}

#[derive(Deserialize, Serialize)]
pub struct Binding {
    pub binding_id: Uuid,
    pub revision: String,
    pub group: Group,
    pub destination_id: String,
    pub destination_label: Option<String>,
    pub members: Vec<Member>,
}

#[derive(Deserialize, Serialize)]
pub struct Pairing {
    pub pairing_id: Uuid,
    pub challenge: Uuid,
    pub expires_at: DateTime<Utc>,
    pub destination_id: String,
    pub group: Option<Group>,
}

#[derive(Deserialize, Serialize)]
pub struct List {
    pub revision: String,
    pub bindings: Vec<Binding>,
    pub pairings: Vec<Pairing>,
    pub destinations: Vec<crate::notifications::Destination>,
    pub next_cursor: Option<String>,
}

//! Normalized routing input from an authenticated provider transport.

use chrono::{DateTime, Utc};

pub struct GroupMessage {
    pub group_id: String,
    pub group_label: Option<String>,
    pub sender_id: String,
    pub message_id: String,
    pub topic_id: Option<String>,
    pub sent_at: DateTime<Utc>,
    pub text: String,
}

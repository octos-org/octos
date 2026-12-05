use serde::{Deserialize, Serialize};

pub const FEATURE: &str = "mcp.elicitation.form_text.v1";
pub const RESPOND: &str = "mcp/elicitation/respond";
pub const REQUESTED: &str = "mcp/elicitation/requested";
pub const CLOSED: &str = "mcp/elicitation/closed";
pub const MAX_TEXT_BYTES: usize = 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Scope {
    pub profile_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub request_id: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Accept,
    Decline,
    Cancel,
}

impl Action {
    pub fn status(self) -> &'static str {
        match self {
            Self::Accept => "submitted",
            Self::Decline => "declined",
            Self::Cancel => "cancelled",
        }
    }
}

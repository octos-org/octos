//! Typed OASP/1.0-draft errors and JSON-RPC 2.0 application error codes.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Standard JSON-RPC 2.0 and OASP/1.0-draft application error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OaspErrorCode {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    /// Generic upstream/server execution failure (`-32000`).
    UpstreamError,
    /// Caller principal is not authorized for the target handle (`-32003`).
    PermissionDenied,
    /// Context handle (`ctx_id` / `parent_ctx_id` / `shared_ctx_id`) not found (`-32010`).
    ContextNotFound,
    /// Task handle (`task_id`) not found (`-32011`).
    TaskNotFound,
    /// Group handle (`group_id`) not found (`-32012`).
    GroupNotFound,
    /// `task.attach` replay cursor fell behind `earliest_seq` (`-32013`).
    ReplayCursorExpired,
    /// Group is sealed or terminal and refuses new member submissions (`-32014`).
    GroupClosed,
    /// Scheduling TTFT/completion deadline unachievable (`-32020`).
    DeadlineMissed,
    /// Requested modality is unsupported by this worker (`-32030`).
    UnsupportedModality,
    /// Any other application or implementation-defined error code.
    Other(i32),
}

impl OaspErrorCode {
    pub fn from_code(code: i32) -> Self {
        match code {
            -32700 => Self::ParseError,
            -32600 => Self::InvalidRequest,
            -32601 => Self::MethodNotFound,
            -32602 => Self::InvalidParams,
            -32603 => Self::InternalError,
            -32000 => Self::UpstreamError,
            -32003 => Self::PermissionDenied,
            -32010 => Self::ContextNotFound,
            -32011 => Self::TaskNotFound,
            -32012 => Self::GroupNotFound,
            -32013 => Self::ReplayCursorExpired,
            -32014 => Self::GroupClosed,
            -32020 => Self::DeadlineMissed,
            -32030 => Self::UnsupportedModality,
            other => Self::Other(other),
        }
    }

    pub fn as_i32(self) -> i32 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::InternalError => -32603,
            Self::UpstreamError => -32000,
            Self::PermissionDenied => -32003,
            Self::ContextNotFound => -32010,
            Self::TaskNotFound => -32011,
            Self::GroupNotFound => -32012,
            Self::ReplayCursorExpired => -32013,
            Self::GroupClosed => -32014,
            Self::DeadlineMissed => -32020,
            Self::UnsupportedModality => -32030,
            Self::Other(c) => c,
        }
    }
}

/// Wire JSON-RPC 2.0 error object returned by an OASP server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn kind(&self) -> OaspErrorCode {
        OaspErrorCode::from_code(self.code)
    }

    /// For `-32013` (`ReplayCursorExpired`), extract `(earliest_seq, latest_seq)`.
    pub fn replay_bounds(&self) -> Option<(u64, u64)> {
        let data = self.data.as_ref()?;
        let earliest = data.get("earliest_seq")?.as_u64()?;
        let latest = data.get("latest_seq")?.as_u64()?;
        Some((earliest, latest))
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OASP RPC error {}: {}", self.code, self.message)
    }
}

/// Top-level error type returned by `oasp-sdk`.
#[derive(Debug)]
pub enum OaspError {
    /// Server returned a JSON-RPC 2.0 error response.
    Rpc(RpcError),
    /// Transport I/O, WebSocket, or HTTP failure.
    Transport(String),
    /// HTTP non-success status code (including HTTP 401 on WS upgrade or REST calls).
    HttpStatus { status: u16, body: String },
    /// JSON serialization/deserialization failure.
    Json(serde_json::Error),
    /// Connection was closed while awaiting a response or event.
    Closed,
    /// Request timed out waiting for server reply.
    Timeout,
    /// Protocol invariant violation or invalid configuration.
    Protocol(String),
}

impl OaspError {
    pub fn rpc_code(&self) -> Option<OaspErrorCode> {
        match self {
            Self::Rpc(e) => Some(e.kind()),
            _ => None,
        }
    }

    pub fn is_context_not_found(&self) -> bool {
        self.rpc_code() == Some(OaspErrorCode::ContextNotFound)
    }

    pub fn is_permission_denied(&self) -> bool {
        self.rpc_code() == Some(OaspErrorCode::PermissionDenied)
    }

    pub fn is_group_closed(&self) -> bool {
        self.rpc_code() == Some(OaspErrorCode::GroupClosed)
    }

    pub fn is_replay_cursor_expired(&self) -> bool {
        self.rpc_code() == Some(OaspErrorCode::ReplayCursorExpired)
    }

    pub fn is_deadline_missed(&self) -> bool {
        self.rpc_code() == Some(OaspErrorCode::DeadlineMissed)
    }

    pub fn replay_bounds(&self) -> Option<(u64, u64)> {
        match self {
            Self::Rpc(e) => e.replay_bounds(),
            _ => None,
        }
    }
}

impl fmt::Display for OaspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(e) => write!(f, "{e}"),
            Self::Transport(msg) => write!(f, "OASP transport error: {msg}"),
            Self::HttpStatus { status, body } if body.is_empty() => {
                write!(f, "OASP HTTP error {status}")
            }
            Self::HttpStatus { status, body } => write!(f, "OASP HTTP error {status}: {body}"),
            Self::Json(e) => write!(f, "OASP JSON error: {e}"),
            Self::Closed => write!(f, "OASP connection closed"),
            Self::Timeout => write!(f, "OASP request timed out"),
            Self::Protocol(msg) => write!(f, "OASP protocol error: {msg}"),
        }
    }
}

impl std::error::Error for OaspError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for OaspError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<std::io::Error> for OaspError {
    fn from(e: std::io::Error) -> Self {
        Self::Transport(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, OaspError>;

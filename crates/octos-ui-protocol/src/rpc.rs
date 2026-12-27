//! JSON-RPC 2.0 envelope types and strict single-line text-frame codec.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{JSON_RPC_VERSION, MAX_TEXT_FRAME_BYTES};

/// Standard JSON-RPC 2.0 and OUP application error codes.
pub mod rpc_error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;

    pub const NOT_FOUND: i64 = -32001;
    pub const PERMISSION_DENIED: i64 = -32003;
    pub const CONFLICT: i64 = -32004;
    pub const FRAME_TOO_LARGE: i64 = -32005;
    pub const UNAVAILABLE: i64 = -32006;
}

/// JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest<P = Value> {
    pub jsonrpc: String,
    pub id: String,
    pub method: String,
    #[serde(default, bound(deserialize = "P: Deserialize<'de> + Default"))]
    pub params: P,
}

impl<P> RpcRequest<P> {
    pub fn new(id: impl Into<String>, method: impl Into<String>, params: P) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION.to_string(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 success response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse<R = Value> {
    pub jsonrpc: String,
    pub id: String,
    pub result: R,
}

impl<R> RpcResponse<R> {
    pub fn new(id: impl Into<String>, result: R) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION.to_string(),
            id: id.into(),
            result,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn parse_error(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::PARSE_ERROR, msg)
    }

    pub fn invalid_request(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::INVALID_REQUEST, msg)
    }

    pub fn method_not_found(method: impl AsRef<str>) -> Self {
        Self::new(
            rpc_error_codes::METHOD_NOT_FOUND,
            format!("method not found: {}", method.as_ref()),
        )
    }

    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::INVALID_PARAMS, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::NOT_FOUND, msg)
    }

    pub fn permission_denied(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::PERMISSION_DENIED, msg)
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::CONFLICT, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(rpc_error_codes::INTERNAL_ERROR, msg)
    }
}

/// JSON-RPC 2.0 error response envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorResponse {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub error: RpcError,
}

impl RpcErrorResponse {
    pub fn new(id: Option<String>, error: RpcError) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION.to_string(),
            id,
            error,
        }
    }
}

/// JSON-RPC 2.0 server->client (or client->server) notification envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification<P = Value> {
    pub jsonrpc: String,
    pub method: String,
    pub params: P,
}

impl<P> RpcNotification<P> {
    pub fn new(method: impl Into<String>, params: P) -> Self {
        Self {
            jsonrpc: JSON_RPC_VERSION.to_string(),
            method: method.into(),
            params,
        }
    }
}

/// Validated JSON-RPC frame parsed from a WebSocket text frame or NDJSON line.
#[derive(Debug, Clone, PartialEq)]
pub enum AppUiFrame {
    Request(RpcRequest<Value>),
    Response(RpcResponse<Value>),
    Error(RpcErrorResponse),
    Notification(RpcNotification<Value>),
}

/// Serialize any wire value into compact single-line JSON.
pub fn to_compact_json<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    serde_json::to_string(value)
}

/// Strip trailing `\r\n` or `\n` from an NDJSON line buffer.
pub fn strip_ndjson_line_ending_bytes(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
}

/// Parse and validate one JSON-RPC 2.0 text frame.
pub fn parse_text_frame(text: &str) -> Result<AppUiFrame, RpcError> {
    if text.len() > MAX_TEXT_FRAME_BYTES {
        return Err(RpcError::new(
            rpc_error_codes::FRAME_TOO_LARGE,
            format!("text frame exceeds {MAX_TEXT_FRAME_BYTES} bytes"),
        )
        .with_data(json!({ "limit_bytes": MAX_TEXT_FRAME_BYTES })));
    }
    if text.trim().is_empty() {
        return Err(RpcError::parse_error("frame is empty"));
    }
    if text.contains('\n') || text.contains('\r') {
        return Err(RpcError::parse_error(
            "frame must be a single-line JSON object",
        ));
    }

    let value: Value =
        serde_json::from_str(text).map_err(|err| RpcError::parse_error(err.to_string()))?;
    let object = value
        .as_object()
        .ok_or_else(|| RpcError::parse_error("envelope must be a JSON object"))?;

    match object.get("jsonrpc").and_then(Value::as_str) {
        Some(JSON_RPC_VERSION) => {}
        Some(v) => {
            return Err(RpcError::invalid_request(format!(
                "unsupported JSON-RPC version: {v}"
            )));
        }
        None => {
            return Err(RpcError::invalid_request(
                "envelope `jsonrpc` must be \"2.0\"",
            ));
        }
    }

    let has_method = object.contains_key("method");
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");

    match (has_method, has_result, has_error) {
        (true, false, false) => match object.get("id") {
            None => {
                let n = serde_json::from_value::<RpcNotification<Value>>(value)
                    .map_err(|err| RpcError::parse_error(err.to_string()))?;
                Ok(AppUiFrame::Notification(n))
            }
            Some(Value::String(_)) => {
                let req = serde_json::from_value::<RpcRequest<Value>>(value)
                    .map_err(|err| RpcError::parse_error(err.to_string()))?;
                Ok(AppUiFrame::Request(req))
            }
            Some(Value::Number(num)) => {
                // Accept numeric ids gracefully by stringifying so standard JSON-RPC clients also work.
                let id_str = num.to_string();
                let mut obj = value;
                if let Some(map) = obj.as_object_mut() {
                    map.insert("id".into(), Value::String(id_str));
                }
                let req = serde_json::from_value::<RpcRequest<Value>>(obj)
                    .map_err(|err| RpcError::parse_error(err.to_string()))?;
                Ok(AppUiFrame::Request(req))
            }
            Some(_) => Err(RpcError::parse_error(
                "rpc envelope `id` must be a string (omit for notifications)",
            )),
        },
        (false, true, false) => {
            let resp = serde_json::from_value::<RpcResponse<Value>>(value)
                .map_err(|err| RpcError::parse_error(err.to_string()))?;
            Ok(AppUiFrame::Response(resp))
        }
        (false, false, true) => {
            let err = serde_json::from_value::<RpcErrorResponse>(value)
                .map_err(|err| RpcError::parse_error(err.to_string()))?;
            Ok(AppUiFrame::Error(err))
        }
        (false, false, false) => Err(RpcError::parse_error(
            "envelope missing method, result, or error",
        )),
        _ => Err(RpcError::parse_error(
            "envelope has conflicting JSON-RPC fields",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_request_and_notification() {
        let req = RpcRequest::new("req-1", "session/list", json!({ "limit": 10 }));
        let raw = to_compact_json(&req).unwrap();
        let parsed = parse_text_frame(&raw).unwrap();
        assert_eq!(parsed, AppUiFrame::Request(req));

        let notif = RpcNotification::new("message/delta", json!({ "delta": "hi" }));
        let raw = to_compact_json(&notif).unwrap();
        let parsed = parse_text_frame(&raw).unwrap();
        assert_eq!(parsed, AppUiFrame::Notification(notif));
    }

    #[test]
    fn rejects_oversized_and_multiline_frames() {
        let big = "a".repeat(MAX_TEXT_FRAME_BYTES + 1);
        let err = parse_text_frame(&big).unwrap_err();
        assert_eq!(err.code, rpc_error_codes::FRAME_TOO_LARGE);

        let err = parse_text_frame("{\"jsonrpc\":\"2.0\"\n}").unwrap_err();
        assert_eq!(err.code, rpc_error_codes::PARSE_ERROR);
    }

    #[test]
    fn current_protocol_version_advertises_oup_v2() {
        let current = crate::UiProtocolVersion::current();
        assert_eq!(current.protocol, "octos-ui/v2");
        assert_eq!(current.protocol, crate::UI_PROTOCOL_V2);
        assert_eq!(current.schema_version, 2);
        assert_eq!(current.schema_version, crate::UI_PROTOCOL_V2_SCHEMA_VERSION);
        assert_eq!(current.schema_version, crate::UI_PROTOCOL_SCHEMA_VERSION);
        assert_eq!(current.jsonrpc, crate::JSON_RPC_VERSION);
        #[allow(deprecated)]
        {
            assert_eq!(crate::UI_PROTOCOL_V1, "octos-ui/v1alpha1");
            assert_ne!(crate::UI_PROTOCOL_V2, crate::UI_PROTOCOL_V1);
        }
    }
}

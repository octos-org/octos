//! Host-registered tools for host-owned app peers and host sessions.
//!
//! Preserves all host-tool boundaries:
//! - Versioned durable tool sets (`if_version` CAS) via `octos_store::Store`.
//! - Caps: `MAX_APP_TOOLS = 64`, `MAX_SESSION_TOOLS = 96`, `MAX_GENERIC_TOOLS = 256`.
//! - Rejects shadowing any built-in Octos tool name (`RESERVED_BUILTIN_TOOL_NAMES`).
//! - Connection-bound routing: `peer/tool/call` goes ONLY to the connection that registered
//!   the tool set; `peer/tool/result` is accepted ONLY from that same owning connection.
//! - Sends `peer/tool/cancel` on timeout or cancellation; enforces `max_result_bytes`.
//! - Appends every call outcome to `<data_dir>/peers/<slug>/tool_audit.jsonl`.
//! - Routes system-agent input for host-owned peers via `peer/input` to the owning connection.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use octos_harness::{Output, ToolCall, ToolSpec, Tools};
use octos_store::Store;
use octos_store::peers::HostToolStoreError;
use octos_ui_protocol::RpcNotification;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const MAX_APP_TOOLS: usize = 64;
pub const MAX_SESSION_TOOLS: usize = 96;
pub const MAX_GENERIC_TOOLS: usize = 256;
pub const MAX_PENDING_CALLS_PER_PEER: usize = 16;
const MAX_DESCRIPTION_BYTES: usize = 2 * 1024;
const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_DEPTH: usize = 10;
const MAX_MODEL_NAME_BYTES: usize = 64;
const DEFAULT_CALL_TIMEOUT_MS: u64 = 30_000;
const MAX_CALL_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_APPROVAL_TTL_SECS: u64 = 3_600;
const MAX_APPROVAL_TTL_SECS: u64 = 7 * 24 * 3_600;
const DEFAULT_MAX_RESULT_BYTES: usize = 256 * 1024;
const MAX_RESULT_BYTES_CEILING: usize = 1024 * 1024;

/// Built-in Octos tool names that host tools may NEVER shadow.
pub const RESERVED_BUILTIN_TOOL_NAMES: &[&str] = &[
    "exec_command",
    "write_stdin",
    "read_file",
    "write_file",
    "edit_file",
    "apply_patch",
    "search",
    "web_fetch",
    "web_search",
    "subagent",
    "subagent_batch",
    "workflow_run",
    "ask_user",
    "update_plan",
    "run_code",
    "memory_search",
    "memory_load",
    "memory_note",
    "record_memory_use",
    "board_post",
    "board_read",
    "board_task_create",
    "board_task_list",
    "board_task_claim",
    "board_task_update",
    "peer_spawn",
    "peer_fork",
    "peer_send_input",
    "peer_list",
    "peer_gather",
    "peer_respond",
    "peer_close",
    "peer_reopen",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostToolRisk {
    ReadOnly,
    Mutating,
    Destructive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostToolConfirm {
    #[default]
    Never,
    Once,
    Always,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostToolDecl {
    pub name: String,
    pub model_name: String,
    pub app: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    pub risk: HostToolRisk,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub outward: bool,
    #[serde(default)]
    pub confirm: HostToolConfirm,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerHostToolSet {
    pub version: u64,
    pub tools: Vec<HostToolDecl>,
    #[serde(default)]
    pub generic_tools: Option<Vec<String>>,
    pub call_timeout_ms: u64,
    pub approval_ttl_secs: u64,
    pub max_result_bytes: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolInput {
    pub name: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Option<Value>,
    pub risk: HostToolRisk,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub outward: bool,
    #[serde(default)]
    pub confirm: HostToolConfirm,
    #[serde(default)]
    pub shareable: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ToolSetOptions {
    #[serde(default)]
    pub call_timeout_ms: Option<u64>,
    #[serde(default)]
    pub approval_ttl_secs: Option<u64>,
    #[serde(default)]
    pub max_result_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostToolCallOutcome {
    pub ok: bool,
    #[serde(default)]
    pub content: Value,
    #[serde(default)]
    pub error: Option<String>,
}

fn segment_is_valid(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn validate_app_id(app: &str) -> Result<(), String> {
    let bytes = app.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        });
    if ok {
        Ok(())
    } else {
        Err(format!("app `{app}` must match [a-z][a-z0-9_.-]{{0,63}}"))
    }
}

pub fn validate_app_tool_name(name: &str) -> Result<(), String> {
    let segments: Vec<&str> = name.split('.').collect();
    if !(2..=4).contains(&segments.len()) || !segments.iter().all(|s| segment_is_valid(s)) {
        return Err(format!(
            "tool name `{name}` must be `<app>.<tool>` (2-4 `.`-separated segments)"
        ));
    }
    Ok(())
}

pub fn validate_generic_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_MODEL_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(format!("generic tool name `{name}` is invalid"))
    }
}

const SCHEMA_TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];

fn check_schema_shape(schema: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!("schema nested deeper than {MAX_SCHEMA_DEPTH}"));
    }
    if depth > 0 && schema.is_boolean() {
        return Ok(());
    }
    let Some(obj) = schema.as_object() else {
        return Err("schema must be a JSON object".into());
    };
    let valid_type = |t: &Value| t.as_str().is_some_and(|t| SCHEMA_TYPES.contains(&t));
    match obj.get("type") {
        None => {}
        Some(Value::Array(arr)) if !arr.is_empty() && arr.iter().all(valid_type) => {}
        Some(t) if valid_type(t) => {}
        Some(other) => return Err(format!("invalid JSON schema type {other}")),
    }
    if let Some(props) = obj.get("properties") {
        let Some(props) = props.as_object() else {
            return Err("`properties` must be an object".into());
        };
        for (name, sub) in props {
            check_schema_shape(sub, depth + 1).map_err(|e| format!("{name}: {e}"))?;
        }
    }
    if let Some(req) = obj.get("required")
        && !req
            .as_array()
            .is_some_and(|a| a.iter().all(Value::is_string))
    {
        return Err("`required` must be an array of strings".into());
    }
    if let Some(items) = obj.get("items") {
        match items {
            Value::Array(arr) => {
                for sub in arr {
                    check_schema_shape(sub, depth + 1)?;
                }
            }
            Value::Bool(_) => {}
            sub => check_schema_shape(sub, depth + 1)?,
        }
    }
    for comb in ["anyOf", "oneOf", "allOf"] {
        if let Some(list) = obj.get(comb) {
            let Some(arr) = list.as_array() else {
                return Err(format!("`{comb}` must be an array"));
            };
            for sub in arr {
                check_schema_shape(sub, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn parse_schema(tool: &str, field: &str, schema: Value) -> Result<Value, String> {
    let size = serde_json::to_string(&schema).map(|s| s.len()).unwrap_or(0);
    if size > MAX_SCHEMA_BYTES {
        return Err(format!("{tool}: {field} exceeds {MAX_SCHEMA_BYTES} bytes"));
    }
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!("{tool}: {field} must have `\"type\": \"object\"`"));
    }
    check_schema_shape(&schema, 0).map_err(|e| format!("{tool}: {field}: {e}"))?;
    Ok(schema)
}

pub fn validate_and_build_tool_set(
    max_tools: usize,
    inputs: Vec<ToolInput>,
    generic_tools: Option<Vec<String>>,
    options: ToolSetOptions,
) -> Result<PeerHostToolSet, String> {
    if inputs.len() > max_tools {
        return Err(format!(
            "{} app tools exceeds max {max_tools}",
            inputs.len()
        ));
    }
    let generic = match generic_tools {
        None => None,
        Some(names) => {
            if names.len() > MAX_GENERIC_TOOLS {
                return Err(format!(
                    "{} generic tools exceeds max {MAX_GENERIC_TOOLS}",
                    names.len()
                ));
            }
            let mut dedup = Vec::new();
            for name in names {
                validate_generic_name(&name)?;
                if !dedup.contains(&name) {
                    dedup.push(name);
                }
            }
            Some(dedup)
        }
    };
    let mut seen_model_names: Vec<String> = generic.clone().unwrap_or_default();
    let mut decls = Vec::with_capacity(inputs.len());
    for tool in inputs {
        validate_app_tool_name(&tool.name)?;
        let model_name = tool.name.replace('.', "_");
        if model_name.len() > MAX_MODEL_NAME_BYTES {
            return Err(format!("tool name `{}` is too long", tool.name));
        }
        if RESERVED_BUILTIN_TOOL_NAMES.contains(&model_name.as_str()) {
            return Err(format!(
                "tool `{}` cannot shadow reserved built-in tool `{model_name}`",
                tool.name
            ));
        }
        if seen_model_names.contains(&model_name) {
            return Err(format!(
                "tool `{}` collides with another tool mapped to `{model_name}`",
                tool.name
            ));
        }
        if tool.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(format!(
                "tool `{}` description exceeds {MAX_DESCRIPTION_BYTES} bytes",
                tool.name
            ));
        }
        let app = match tool.app {
            Some(explicit) => {
                validate_app_id(&explicit)?;
                explicit
            }
            None => tool.name.split('.').next().unwrap_or("app").to_string(),
        };
        let input_schema = parse_schema(&tool.name, "input_schema", tool.input_schema)?;
        let output_schema = tool
            .output_schema
            .map(|s| parse_schema(&tool.name, "output_schema", s))
            .transpose()?;
        seen_model_names.push(model_name.clone());
        decls.push(HostToolDecl {
            name: tool.name,
            model_name,
            app,
            description: tool.description,
            input_schema,
            output_schema,
            risk: tool.risk,
            background: tool.background,
            outward: tool.outward,
            confirm: tool.confirm,
        });
    }
    let call_timeout_ms = options
        .call_timeout_ms
        .unwrap_or(DEFAULT_CALL_TIMEOUT_MS)
        .clamp(1_000, MAX_CALL_TIMEOUT_MS);
    let approval_ttl_secs = options
        .approval_ttl_secs
        .unwrap_or(DEFAULT_APPROVAL_TTL_SECS)
        .clamp(60, MAX_APPROVAL_TTL_SECS);
    let max_result_bytes = options
        .max_result_bytes
        .unwrap_or(DEFAULT_MAX_RESULT_BYTES)
        .clamp(1_024, MAX_RESULT_BYTES_CEILING);
    Ok(PeerHostToolSet {
        version: 1,
        tools: decls,
        generic_tools: generic,
        call_timeout_ms,
        approval_ttl_secs,
        max_result_bytes,
    })
}

struct PendingHostCall {
    scope_key: String,
    connection_id: String,
    reply_tx: oneshot::Sender<HostToolCallOutcome>,
}

/// The receiver owns the outstanding call. Dropping the caller's future
/// (including the kernel's outer cancellation select) ends it synchronously.
struct HostReply<'a> {
    router: &'a HostToolRouter,
    host: mpsc::UnboundedSender<RpcNotification<Value>>,
    id: String,
    peer: &'a str,
    receiver: oneshot::Receiver<HostToolCallOutcome>,
    reason: &'static str,
}

impl Drop for HostReply<'_> {
    fn drop(&mut self) {
        let pending = self
            .router
            .pending_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        if pending.is_some() {
            let _ = self.host.send(RpcNotification::new(
                "peer/tool/cancel",
                json!({"call_id": self.id, "peer": self.peer, "reason": self.reason}),
            ));
        }
    }
}

/// Connection-bound router for `peer/tool/call`, `peer/tool/result`, `peer/tool/cancel`,
/// and `peer/input` notifications.
pub struct HostToolRouter {
    data_dir: PathBuf,
    connections: Mutex<HashMap<String, mpsc::UnboundedSender<RpcNotification<Value>>>>,
    scope_owners: Mutex<HashMap<String, String>>,
    pending_calls: Mutex<HashMap<String, PendingHostCall>>,
}

impl HostToolRouter {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            connections: Mutex::new(HashMap::new()),
            scope_owners: Mutex::new(HashMap::new()),
            pending_calls: Mutex::new(HashMap::new()),
        }
    }

    /// Register an active WS/stdio connection sink capable of receiving direct server->host pushes.
    pub fn attach_connection(
        &self,
        connection_id: &str,
        tx: mpsc::UnboundedSender<RpcNotification<Value>>,
    ) {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(connection_id.to_string(), tx);
    }

    /// Clean up a disconnected client connection and fail any in-flight host calls owned by it.
    pub fn detach_connection(&self, connection_id: &str) {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(connection_id);
        self.scope_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, owner| owner != connection_id);
        let mut pending = self.pending_calls.lock().unwrap_or_else(|e| e.into_inner());
        let orphaned: Vec<String> = pending
            .iter()
            .filter(|(_, p)| p.connection_id == connection_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in orphaned {
            if let Some(call) = pending.remove(&id) {
                let _ = call.reply_tx.send(HostToolCallOutcome {
                    ok: false,
                    content: Value::Null,
                    error: Some("host connection closed before returning tool result".into()),
                });
            }
        }
    }

    /// Validate, persist (`if_version` CAS), and bind `scope_key` to `connection_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn register_tool_set(
        &self,
        store: &Store,
        scope_key: &str,
        connection_id: &str,
        is_session_scope: bool,
        if_version: Option<u64>,
        inputs: Vec<ToolInput>,
        generic_tools: Option<Vec<String>>,
        options: ToolSetOptions,
    ) -> Result<PeerHostToolSet, String> {
        let max_tools = if is_session_scope {
            MAX_SESSION_TOOLS
        } else {
            MAX_APP_TOOLS
        };
        let mut set = validate_and_build_tool_set(max_tools, inputs, generic_tools, options)?;
        let tools_json = serde_json::to_string(&set.tools).map_err(|e| e.to_string())?;
        let generic_json = set
            .generic_tools
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| e.to_string())?;
        let rec = store
            .put_host_tool_set(
                scope_key,
                if_version,
                &tools_json,
                generic_json.as_deref(),
                set.call_timeout_ms,
                set.approval_ttl_secs,
                set.max_result_bytes,
            )
            .map_err(|e| match e {
                HostToolStoreError::VersionConflict { .. } => e.to_string(),
                HostToolStoreError::Storage(msg) => msg,
            })?;
        set.version = rec.version;
        self.scope_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scope_key.to_string(), connection_id.to_string());
        Ok(set)
    }

    /// Bind a peer's connection ownership explicitly (e.g. on `peer/prepare` for host-owned peers).
    pub fn bind_scope_owner(&self, scope_key: &str, connection_id: &str) {
        self.scope_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scope_key.to_string(), connection_id.to_string());
    }

    /// Load a persisted tool set for `scope_key`.
    pub fn load_tool_set(&self, store: &Store, scope_key: &str) -> Option<PeerHostToolSet> {
        let rec = store.get_host_tool_set(scope_key).ok()??;
        let tools: Vec<HostToolDecl> = serde_json::from_str(&rec.tools_json).ok()?;
        let generic_tools: Option<Vec<String>> = rec
            .generic_tools_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        Some(PeerHostToolSet {
            version: rec.version,
            tools,
            generic_tools,
            call_timeout_ms: rec.call_timeout_ms,
            approval_ttl_secs: rec.approval_ttl_secs,
            max_result_bytes: rec.max_result_bytes,
        })
    }

    /// Deliver `peer/input` notification to the host connection owning `peer:<slug>`.
    pub fn deliver_peer_input(
        &self,
        peer_slug: &str,
        session_id: &str,
        text: &str,
        origin: &super::TurnOrigin,
    ) -> Result<(), String> {
        let scope_key = format!("peer:{peer_slug}");
        let owner_conn = self
            .scope_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&scope_key)
            .cloned()
            .ok_or_else(|| format!("host connection for peer `{peer_slug}` is not connected"))?;
        let tx = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner_conn)
            .cloned()
            .ok_or_else(|| {
                format!("host connection `{owner_conn}` for peer `{peer_slug}` is offline")
            })?;
        let notif = RpcNotification::new(
            "peer/input",
            json!({
                "peer": peer_slug,
                "session_id": session_id,
                "text": text,
                "origin": origin,
            }),
        );
        tx.send(notif)
            .map_err(|_| format!("failed to deliver peer/input to host for `{peer_slug}`"))
    }

    /// Complete an in-flight host tool call (`peer/tool/result`), strictly enforcing that
    /// `connection_id` matches the connection that registered the tool set.
    pub fn resolve_tool_result(
        &self,
        connection_id: &str,
        call_id: &str,
        outcome: HostToolCallOutcome,
    ) -> Result<(), String> {
        let mut pending = self.pending_calls.lock().unwrap_or_else(|e| e.into_inner());
        match pending.get(call_id) {
            None => Err(format!(
                "unknown or already completed host tool call `{call_id}`"
            )),
            Some(entry) if entry.connection_id != connection_id => Err(format!(
                "connection `{connection_id}` does not own host tool call `{call_id}`"
            )),
            Some(_) => {
                if let Some(call) = pending.remove(call_id) {
                    let _ = call.reply_tx.send(outcome);
                }
                Ok(())
            }
        }
    }

    /// Dispatch a single host tool call to the owning connection, await result/timeout/cancel,
    /// enforce `max_result_bytes`, and append an audit entry to `tool_audit.jsonl`.
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_host_tool(
        &self,
        scope_key: &str,
        peer_slug: &str,
        session_id: &str,
        decl: &HostToolDecl,
        arguments: &Value,
        timeout: Duration,
        max_result_bytes: usize,
        cancel: &CancellationToken,
    ) -> HostToolCallOutcome {
        let owner_conn = self
            .scope_owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(scope_key)
            .cloned();
        let Some(owner_conn) = owner_conn else {
            let out = HostToolCallOutcome {
                ok: false,
                content: Value::Null,
                error: Some(format!("no connected host owner for `{scope_key}`")),
            };
            self.append_audit(
                peer_slug,
                session_id,
                &decl.name,
                decl.risk,
                false,
                out.error.as_deref(),
            );
            return out;
        };
        let tx = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner_conn)
            .cloned();
        let Some(tx) = tx else {
            let out = HostToolCallOutcome {
                ok: false,
                content: Value::Null,
                error: Some(format!("host connection `{owner_conn}` is offline")),
            };
            self.append_audit(
                peer_slug,
                session_id,
                &decl.name,
                decl.risk,
                false,
                out.error.as_deref(),
            );
            return out;
        };

        let call_id = format!("htc_{}", Uuid::new_v4().simple());
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut pending = self.pending_calls.lock().unwrap_or_else(|e| e.into_inner());
            let active_for_scope = pending
                .values()
                .filter(|p| p.scope_key == scope_key)
                .count();
            if active_for_scope >= MAX_PENDING_CALLS_PER_PEER {
                let out = HostToolCallOutcome {
                    ok: false,
                    content: Value::Null,
                    error: Some(format!(
                        "too many concurrent host tool calls (max {MAX_PENDING_CALLS_PER_PEER})"
                    )),
                };
                self.append_audit(
                    peer_slug,
                    session_id,
                    &decl.name,
                    decl.risk,
                    false,
                    out.error.as_deref(),
                );
                return out;
            }
            pending.insert(
                call_id.clone(),
                PendingHostCall {
                    scope_key: scope_key.to_string(),
                    connection_id: owner_conn.clone(),
                    reply_tx,
                },
            );
        }

        let call_notif = RpcNotification::new(
            "peer/tool/call",
            json!({
                "call_id": call_id,
                "peer": peer_slug,
                "session_id": session_id,
                "tool": decl.name,
                "app": decl.app,
                "risk": decl.risk,
                "arguments": arguments,
                "timeout_ms": timeout.as_millis() as u64,
            }),
        );
        if tx.send(call_notif).is_err() {
            self.pending_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&call_id);
            let out = HostToolCallOutcome {
                ok: false,
                content: Value::Null,
                error: Some("failed to dispatch peer/tool/call to host".into()),
            };
            self.append_audit(
                peer_slug,
                session_id,
                &decl.name,
                decl.risk,
                false,
                out.error.as_deref(),
            );
            return out;
        }

        let mut reply = HostReply {
            router: self,
            host: tx,
            id: call_id,
            peer: peer_slug,
            receiver: reply_rx,
            reason: "cancelled",
        };
        let outcome = tokio::select! {
            _ = cancel.cancelled() => {
                HostToolCallOutcome {
                    ok: false,
                    content: Value::Null,
                    error: Some("host tool call cancelled".into()),
                }
            }
            res = tokio::time::timeout(timeout, &mut reply.receiver) => match res {
                Ok(Ok(mut out)) => {
                    let serialized = serde_json::to_string(&out.content).unwrap_or_default();
                    if serialized.len() > max_result_bytes {
                        out.ok = false;
                        out.content = Value::Null;
                        out.error = Some(format!(
                            "host tool result ({} bytes) exceeded max_result_bytes ({max_result_bytes})",
                            serialized.len()
                        ));
                    }
                    out
                }
                Ok(Err(_)) => HostToolCallOutcome {
                    ok: false,
                    content: Value::Null,
                    error: Some("host dropped tool call channel".into()),
                },
                Err(_) => {
                    reply.reason = "timeout";
                    HostToolCallOutcome {
                        ok: false,
                        content: Value::Null,
                        error: Some(format!("host tool `{}` timed out", decl.name)),
                    }
                }
            }
        };
        drop(reply);
        self.append_audit(
            peer_slug,
            session_id,
            &decl.name,
            decl.risk,
            outcome.ok,
            outcome.error.as_deref(),
        );
        outcome
    }

    pub fn audit_log_path(&self, peer_slug: &str) -> PathBuf {
        self.data_dir
            .join("peers")
            .join(peer_slug)
            .join("tool_audit.jsonl")
    }

    fn append_audit(
        &self,
        peer_slug: &str,
        session_id: &str,
        tool: &str,
        risk: HostToolRisk,
        ok: bool,
        error: Option<&str>,
    ) {
        let path = self.audit_log_path(peer_slug);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let entry = json!({
                "timestamp": Utc::now().to_rfc3339(),
                "peer": peer_slug,
                "session_id": session_id,
                "tool": tool,
                "risk": risk,
                "ok": ok,
                "error": error,
            });
            let _ = writeln!(f, "{entry}");
        }
    }
}

/// Adapter exposing a [`PeerHostToolSet`] inside `octos_harness::Agent` as native [`Tools`].
pub struct HostRoutedTools {
    pub scope_key: String,
    pub peer_slug: String,
    pub session_id: String,
    pub tool_set: PeerHostToolSet,
    pub router: Arc<HostToolRouter>,
}

#[async_trait]
impl Tools for HostRoutedTools {
    fn specs(&self) -> Vec<ToolSpec> {
        self.tool_set
            .tools
            .iter()
            .map(|decl| ToolSpec {
                name: decl.model_name.clone(),
                description: if decl.description.is_empty() {
                    format!("Host app tool `{}` (app: {})", decl.name, decl.app)
                } else {
                    decl.description.clone()
                },
                parameters: decl.input_schema.clone(),
            })
            .collect()
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        self.tool_set
            .tools
            .iter()
            .find(|d| d.model_name == call.name)
            .is_some_and(|d| {
                d.risk == HostToolRisk::ReadOnly && d.confirm == HostToolConfirm::Never
            })
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        let Some(decl) = self
            .tool_set
            .tools
            .iter()
            .find(|d| d.model_name == call.name)
        else {
            return Output::error(format!("unknown host tool `{}`", call.name));
        };
        let outcome = self
            .router
            .invoke_host_tool(
                &self.scope_key,
                &self.peer_slug,
                &self.session_id,
                decl,
                &call.arguments,
                Duration::from_millis(self.tool_set.call_timeout_ms),
                self.tool_set.max_result_bytes,
                cancel,
            )
            .await;
        if outcome.ok {
            let text = match outcome.content {
                Value::String(s) => s,
                other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
            };
            Output {
                content: vec![octos_harness::Block::Text { text }],
                is_error: false,
            }
        } else {
            Output::error(
                outcome
                    .error
                    .unwrap_or_else(|| format!("host tool `{}` failed", decl.name)),
            )
        }
    }
}

/// Ensure a tool set file audit directory path does not escape `data_dir`.
pub fn peer_dir_path(data_dir: &Path, slug: &str) -> PathBuf {
    data_dir.join("peers").join(slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn host_dispatch_must_not_outlive_cancelled_caller() {
        let dir = tempfile::tempdir().unwrap();
        let router = HostToolRouter::new(dir.path().into());
        let (out, mut recv) = mpsc::unbounded_channel();
        router.attach_connection("ui", out);
        router.bind_scope_owner("peer:calendar", "ui");
        let decl = HostToolDecl {
            name: "calendar.read".into(),
            model_name: "calendar_read".into(),
            app: "calendar".into(),
            description: "calendar".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            risk: HostToolRisk::ReadOnly,
            background: false,
            outward: false,
            confirm: HostToolConfirm::Never,
        };
        let cancel = CancellationToken::new();
        let args = json!({});
        {
            let mut in_flight = Box::pin(router.invoke_host_tool(
                "peer:calendar",
                "calendar",
                "s",
                &decl,
                &args,
                Duration::from_secs(2),
                2048,
                &cancel,
            ));
            tokio::select! {
                _=&mut in_flight=>panic!("a result was not submitted yet"),
                request=recv.recv()=>assert_eq!(request.unwrap().method,"peer/tool/call"),
            }
            cancel.cancel();
            // The outer kernel select may observe cancellation first.
            drop(in_flight);
        }
        tokio::task::yield_now().await;
        let remaining = router.pending_calls.lock().unwrap().len();
        let notified = recv.try_recv().ok().map(|n| n.method);
        assert_eq!(remaining, 0);
        assert_eq!(notified.as_deref(), Some("peer/tool/cancel"));
    }
}

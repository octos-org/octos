use super::*;
use octos_agent::mcp::{McpServerConfig, text};
use octos_core::ui_protocol::mcp_text::{self as wire, Action, Scope};
use serde::Deserialize;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
pub(super) use wire::{FEATURE, RESPOND};

#[derive(Default)]
pub(crate) struct Connection {
    disconnected: CancellationToken,
    pending: StdMutex<HashMap<String, Pending>>,
}

struct Pending {
    scope: Scope,
    field: String,
    responder: oneshot::Sender<text::Answer>,
}

pub(super) struct Ui {
    pub(super) ws: Arc<dyn TurnConnection>,
    pub(super) connection: Arc<Connection>,
    pub(super) profile_id: String,
    pub(super) session_id: SessionKey,
    pub(super) turn_id: TurnId,
}

impl text::Ui for Ui {
    fn disconnected(&self) -> CancellationToken {
        self.connection.disconnected.clone()
    }

    fn open(
        &self,
        config: &McpServerConfig,
        policy: &text::Policy,
        responder: oneshot::Sender<text::Answer>,
    ) -> eyre::Result<text::CloseForm> {
        let scope = Scope {
            profile_id: self.profile_id.clone(),
            session_id: self.session_id.0.clone(),
            turn_id: self.turn_id.0.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        };
        {
            let mut pending = self.connection.pending.lock().expect("MCP text forms");
            eyre::ensure!(
                pending.len() < 8
                    && !self.connection.disconnected.is_cancelled()
                    && self.ws.snapshot_live_features().mcp_text,
                "no available MCP form owner"
            );
            pending.insert(
                scope.request_id.clone(),
                Pending {
                    scope: scope.clone(),
                    field: policy.field.clone(),
                    responder,
                },
            );
        }
        let mut view = View {
            ws: self.ws.clone(),
            connection: self.connection.clone(),
            scope,
            reason: "unavailable",
        };
        let mut params = serde_json::to_value(&view.scope)?;
        params["connector_id"] = json!(config.connector_id());
        params["connector_name"] = json!(config.display_name());
        params["message"] = json!(policy.message);
        params["field"] = json!({"name": policy.field, "type": "string", "required": true});
        if let Some(title) = &policy.title {
            params["field"]["title"] = json!(title);
        }
        send_raw_notification_ephemeral(self.ws.as_ref(), wire::REQUESTED, params)
            .map_err(|error| eyre::eyre!("could not send MCP form: {error:?}"))?;
        Ok(Box::new(move |reason| {
            view.reason = reason;
            drop(view);
        }))
    }
}

struct View {
    ws: Arc<dyn TurnConnection>,
    connection: Arc<Connection>,
    scope: Scope,
    reason: &'static str,
}

impl Drop for View {
    fn drop(&mut self) {
        self.connection
            .pending
            .lock()
            .expect("MCP text forms")
            .remove(&self.scope.request_id);
        let mut params = json!(self.scope);
        params["reason"] = json!(self.reason);
        let _ = send_raw_notification_ephemeral(self.ws.as_ref(), wire::CLOSED, params);
    }
}

fn unavailable() -> RpcError {
    RpcError::invalid_request("MCP form unavailable")
        .with_data(json!({"kind": "elicitation_unavailable"}))
}

fn respond(
    connection: &Connection,
    params: &Value,
) -> Result<(Scope, Action, oneshot::Receiver<()>), RpcError> {
    let scope: Scope = Scope::deserialize(params).map_err(|_| unavailable())?;
    let mut pending = connection.pending.lock().expect("MCP text forms");
    let entry = pending
        .get(&scope.request_id)
        .filter(|entry| {
            entry.scope == scope
                && !entry.responder.is_closed()
                && !connection.disconnected.is_cancelled()
        })
        .ok_or_else(unavailable)?;
    let invalid = || {
        RpcError::invalid_params(
            "expected one nonblank text field or a content-free cancel or decline",
        )
    };
    let action: Action = Action::deserialize(&params["action"]).map_err(|_| invalid())?;
    let count = params.as_object().expect("scope is an object").len();
    let content = match (action, params.get("content"), count) {
        (Action::Accept, Some(Value::Object(content)), 6) if content.len() == 1 => {
            content
                .get(&entry.field)
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty() && value.len() <= wire::MAX_TEXT_BYTES)
                .ok_or_else(invalid)?;
            Some(content.clone())
        }
        (Action::Cancel | Action::Decline, None, 5) => None,
        _ => return Err(invalid()),
    };
    let entry = pending
        .remove(&scope.request_id)
        .expect("form still held under the same lock");
    let (sent, ack) = oneshot::channel();
    entry
        .responder
        .send(text::Answer {
            action,
            content,
            sent,
        })
        .map_err(|_| unavailable())?;
    Ok((scope, action, ack))
}

pub(super) fn dispatch(ws: &WsConnection, request: &RpcRequest<Value>, enabled: bool) {
    let id = request.id.clone();
    let answer = if enabled && ws.server_owns_turns() {
        respond(&ws.mcp_text, &request.params)
    } else {
        Err(RpcError::method_not_supported(wire::RESPOND))
    };
    match answer {
        Ok((scope, action, ack)) => {
            let ws = ws.clone();
            tokio::spawn(async move {
                if ack.await.is_ok() {
                    let result = json!({"request_id": scope.request_id, "status": action.status()});
                    let _ = send_rpc_result(&ws, id, result);
                } else {
                    let _ = send_rpc_error(&ws, Some(id), unavailable());
                }
            });
        }
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

pub(super) fn advertise(capabilities: &mut UiProtocolCapabilities) {
    push_capability_feature(&mut capabilities.supported_features, wire::FEATURE);
    capabilities.supported_methods.push(wire::RESPOND.into());
    capabilities
        .supported_notifications
        .extend([wire::REQUESTED.into(), wire::CLOSED.into()]);
}

pub(super) fn for_turn(
    ws: &Arc<dyn TurnConnection>,
    enabled: bool,
    profile_id: &str,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Option<Arc<dyn text::Ui>> {
    if !enabled {
        return None;
    }
    Some(Arc::new(Ui {
        ws: ws.clone(),
        connection: ws.as_ref().mcp_text()?,
        profile_id: profile_id.into(),
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
    }))
}

impl WsConnection {
    pub(super) fn mark_failed(&self) {
        self.failure_signal().mark_failed();
        self.mcp_text.disconnected.cancel();
    }
}

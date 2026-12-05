//! Person-controlled connector access in one canonical Chat (UPCR-R0B2F353C).
use super::{AppState, ConnectionUiFeatures, raw_scoped_llm_profile_id, validate_session_scope};
use crate::profiles::{ProfileStore, UserProfile};
use crate::runtime::chat_workspace::{
    ConnectorGrant, ConnectorGrants, connector_grants as grants, connector_revisions as revisions,
};
use octos_core::SessionKey;
use octos_ui_protocol::ui_protocol::RpcError;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) const FEATURE: &str = "mcp.chat_consent.v1";
pub(super) const SET_ACCESS: &str = "mcp/chat/set_access";
pub(super) const FORGET_TOOL: &str = "mcp/chat/forget_tool";

pub(super) fn available(state: &AppState, features: ConnectionUiFeatures) -> bool {
    features.chat_connector_consent
        && features.typed_approvals
        && !features.stdio_transport
        && state.host_managed.is_none()
        && state.profile_store.is_some()
}

fn unavailable() -> RpcError {
    RpcError::permission_denied("Connector access is unavailable for this Chat or connector")
}

struct ChatAccess {
    store: Arc<ProfileStore>,
    session: SessionKey,
    profile: String,
}

impl ChatAccess {
    fn resolve(
        state: &AppState,
        caller: Option<&str>,
        session: &SessionKey,
    ) -> Result<Self, RpcError> {
        let profile = raw_scoped_llm_profile_id(None, Some(session), caller)?;
        validate_session_scope(state.server_runtime(), session, Some(&profile), caller)?;
        if session.profile_id() != Some(profile.as_str())
            || session.channel() != "api"
            || session.topic().is_some()
        {
            return Err(unavailable());
        }
        Ok(Self {
            store: state.profile_store.clone().ok_or_else(unavailable)?,
            session: session.clone(),
            profile,
        })
    }

    fn load(
        &self,
    ) -> Result<
        (
            revisions::ProfileLock,
            UserProfile,
            PathBuf,
            ConnectorGrants,
        ),
        RpcError,
    > {
        if !self.store.profile_path(&self.profile).is_file() {
            return Err(unavailable());
        }
        let lock = revisions::ProfileLock::acquire(&self.store, &self.profile)
            .map_err(|_| unavailable())?;
        let profile = self
            .store
            .get(&self.profile)
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        let dir = self.store.resolve_data_dir(&profile);
        let grants = grants::read(&dir, &self.profile, &self.session).map_err(|_| unavailable())?;
        Ok((lock, profile, dir, grants))
    }
}

fn view(grant: Option<&ConnectorGrant>) -> Value {
    json!({"enabled":grant.is_some(), "always_allowed_tools":grant.map(|g| &g.tools).into_iter().flatten().collect::<Vec<_>>()})
}

pub(super) fn project(
    state: &AppState,
    caller: Option<&str>,
    session: &SessionKey,
    result: &mut Value,
) {
    let Ok((lock, profile, _, grants)) =
        ChatAccess::resolve(state, caller, session).and_then(|chat| chat.load())
    else {
        return;
    };
    let ids = octos_agent::mcp::unique_chat_connector_ids(&profile.config.mcp_servers);
    let Ok(current) = lock.read() else { return };
    let Some(rows) = result["servers"].as_array_mut() else {
        return;
    };
    let mut status_ids = std::collections::HashSet::new();
    let mut ambiguous = std::collections::HashSet::new();
    for id in rows.iter().filter_map(|row| row["id"].as_str()) {
        if !status_ids.insert(id) {
            ambiguous.insert(id.to_owned());
        }
    }
    for row in rows {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        if !ids.contains(id)
            || ambiguous.contains(id)
            || row["enabled"] != true
            || !profile
                .config
                .mcp_servers
                .iter()
                .any(|cfg| cfg.enabled && cfg.id.as_deref() == Some(id))
        {
            continue;
        }
        row["chat_access"] = view(
            grants
                .get(id)
                .filter(|g| current.get(id) == Some(&g.binding)),
        );
    }
}

fn text<'a>(params: &'a Value, field: &str) -> Result<&'a str, RpcError> {
    params[field]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("{field} is required")))
}

pub(super) fn change(
    state: &AppState,
    caller: Option<&str>,
    method: &str,
    params: &Value,
) -> Result<Value, RpcError> {
    let session = SessionKey(text(params, "session_id")?.to_owned());
    let chat = ChatAccess::resolve(state, caller, &session)?;
    let id = text(params, "connector_id")?;
    let (lock, profile, dir, _) = chat.load()?;
    let grant = match method {
        SET_ACCESS => {
            let enable = params["enabled"]
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("enabled must be a boolean"))?;
            let binding = if enable {
                revisions::eligible(&profile.config.mcp_servers, id).ok_or_else(unavailable)?;
                Some(lock.enable(id).map_err(|_| unavailable())?)
            } else {
                None
            };
            grants::set_access(&dir, &chat.profile, &session, id, binding)
        }
        FORGET_TOOL => grants::forget_tool(
            &dir,
            &chat.profile,
            &session,
            id,
            text(params, "tool_name")?,
        ),
        _ => return Err(RpcError::method_not_supported(method)),
    }
    .map_err(|_| unavailable())?;
    let revision = lock.revision(id).map_err(|_| unavailable())?;
    Ok(
        json!({"session_id": session, "connector_id": id, "chat_access":view(grant.as_ref().filter(|g| Some(g.binding)==revision))}),
    )
}

/// This snapshot belongs to the registry for one admitted person-facing turn.
/// The two tokens keep revokes live while a tool is awaiting the user's answer.
struct ConnectorToolAccess {
    chat: Arc<ChatAccess>,
    requester: Arc<super::UiProtocolApprovalRequester>,
    connector: String,
    binding: uuid::Uuid,
    incarnation: uuid::Uuid,
    data_dir: PathBuf,
    revisions_file: PathBuf,
    _profile_token: Arc<tokio_util::sync::CancellationToken>,
    revoked: Arc<tokio_util::sync::CancellationToken>,
}

impl ConnectorToolAccess {
    fn durable_grant_is_current(&self) -> bool {
        revisions::read_revisions(&self.revisions_file)
            .is_ok_and(|current| current.get(&self.connector) == Some(&self.binding))
            && grants::read(&self.data_dir, &self.chat.profile, &self.chat.session).is_ok_and(
                |grants| {
                    grants.get(&self.connector).is_some_and(|grant| {
                        grant.binding == self.binding && grant.incarnation == self.incarnation
                    })
                },
            )
    }

    async fn wait_for_revocation(self: Arc<Self>) {
        // Local writes signal immediately. Other processes publish to the same
        // atomic records. Observe them only while an approval or call is pending.
        let observe_records = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let access = self.clone();
                let current =
                    tokio::task::spawn_blocking(move || access.durable_grant_is_current()).await;
                if !matches!(current, Ok(true)) {
                    self.revoked.cancel();
                    return;
                }
            }
        };
        tokio::select! {
            _ = self.revoked.cancelled() => {}
            _ = observe_records => {}
        }
    }

    fn permit(
        self: &Arc<Self>,
        tool: &str,
        remember: bool,
    ) -> eyre::Result<(octos_agent::mcp::McpChatPermit, bool)> {
        let chat = &self.chat;
        let (lock, profile, dir, _) = chat
            .load()
            .map_err(|_| eyre::eyre!("Chat connector access expired"))?;
        eyre::ensure!(
            dir == self.data_dir
                && revisions::eligible(&profile.config.mcp_servers, &self.connector).is_some()
                && lock.revision(&self.connector)? == Some(self.binding)
                && !self.revoked.is_cancelled(),
            "Chat connector access expired"
        );
        if remember {
            grants::remember_tool(
                &dir,
                &chat.profile,
                &chat.session,
                &self.connector,
                self.incarnation,
                tool,
            )?;
        }
        let (record_lock, active) = grants::locked(&dir, &chat.profile, &chat.session)?;
        let grant = active
            .get(&self.connector)
            .filter(|g| g.binding == self.binding && g.incarnation == self.incarnation)
            .ok_or_else(|| eyre::eyre!("Chat connector access expired"))?;
        Ok((
            octos_agent::mcp::McpChatPermit {
                dispatch_guard: Box::new((lock, record_lock)),
                revoked: Box::pin(self.clone().wait_for_revocation()),
            },
            grant.tools.contains(tool),
        ))
    }
}

#[async_trait::async_trait]
impl octos_agent::mcp::McpChatApproval for ConnectorToolAccess {
    async fn authorize(
        self: Arc<Self>,
        tool: &str,
        args: &Value,
    ) -> eyre::Result<octos_agent::mcp::McpChatPermit> {
        use octos_ui_protocol::ui_protocol::{
            ApprovalId, ApprovalMcpToolDetails, ApprovalRequestedEvent, ApprovalTypedDetails,
        };
        let arguments = args
            .as_object()
            .cloned()
            .ok_or_else(|| eyre::eyre!("MCP arguments must be an object"))?;
        let (permit, remembered) = self.permit(tool, false)?;
        if remembered {
            return Ok(permit);
        }
        drop(permit);
        let r = &self.requester;
        let mut event = ApprovalRequestedEvent::generic(
            r.session_id.clone(),
            ApprovalId::new(),
            r.turn_id.clone(),
            tool,
            format!("Use connector tool {tool}?"),
            format!("Connector: {}", self.connector),
        );
        event.approval_kind = Some("mcp_tool".into());
        event.typed_details = Some(ApprovalTypedDetails::mcp_tool(ApprovalMcpToolDetails {
            connector_id: self.connector.clone(),
            tool_name: tool.into(),
            arguments,
        }));
        let remember = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let revoked = self.revoked.clone();
        let consent = crate::ui_stores::approvals::ConnectorDecision {
            remember: remember.clone(),
            revoked: Arc::new(move || revoked.is_cancelled()),
        };
        let decision = tokio::select! {
            biased;
            _ = self.clone().wait_for_revocation() => eyre::bail!("Chat connector access revoked before sending"),
            decision = r.request_event(event, true, Some(consent), None) => decision,
        };
        eyre::ensure!(
            matches!(decision, octos_agent::ToolApprovalDecision::Approve),
            "Chat connector call declined"
        );
        Ok(self
            .permit(tool, remember.load(std::sync::atomic::Ordering::Acquire))?
            .0)
    }
}

pub(super) fn register(
    requester: Arc<super::UiProtocolApprovalRequester>,
    profile: &crate::runtime::profile::ProfileRuntime,
    registry: &mut octos_agent::ToolRegistry,
) {
    let Some(client) = profile.mcp_client.as_ref() else {
        return;
    };
    let Ok(chat) = ChatAccess::resolve(
        &requester.state,
        Some(&profile.profile_id),
        &requester.session_id,
    ) else {
        return;
    };
    let chat = Arc::new(chat);
    let Ok((lock, persisted, dir, grants)) = chat.load() else {
        return;
    };
    if dir != profile.data_dir {
        return;
    }
    let Ok(current) = lock.read() else { return };
    let mut authorized = std::collections::HashMap::new();
    for (id, grant) in grants {
        let Some(cfg) = revisions::eligible(&persisted.config.mcp_servers, &id) else {
            continue;
        };
        if current.get(&id) != Some(&grant.binding) || !client.connected_for_chat(cfg) {
            continue;
        }
        let parent = grants::token(grant.binding, None);
        let revoked = grants::token(grant.incarnation, Some(&parent));
        let access: Arc<dyn octos_agent::mcp::McpChatApproval> = Arc::new(ConnectorToolAccess {
            chat: chat.clone(),
            requester: requester.clone(),
            connector: id.clone(),
            binding: grant.binding,
            incarnation: grant.incarnation,
            data_dir: dir.clone(),
            revisions_file: lock.revisions.clone(),
            _profile_token: parent,
            revoked,
        });
        authorized.insert(id, access);
    }
    client.register_chat_tools(registry, &authorized);
}

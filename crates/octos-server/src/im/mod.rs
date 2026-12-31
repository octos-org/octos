//! Native IM channel management API and cryptographically verified webhook endpoints
//! for Feishu (飞书), WeCom (企业微信), Slack, and Telegram.

pub mod bridge;
pub mod crypto;
pub mod store;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use octos_ui_protocol::{PermissionProfile, RpcError, rpc_error_codes};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthIdentity;

pub use bridge::{ImBridge, ImTurnDispatchResult, InboundImMessage};
pub use store::{
    ImChannelConfig, ImChannelStats, ImChannelStore, ImChannelView, ImCredentials,
    ImCredentialsSummary, ImProvider,
};

#[derive(Debug)]
pub struct ImApiError {
    status: StatusCode,
    message: String,
}

impl ImApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: msg.into(),
        }
    }

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: msg.into(),
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }

    fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
        }
    }
}

impl IntoResponse for ImApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn can_manage_channel(identity: &AuthIdentity, cfg: &ImChannelConfig) -> bool {
    identity.is_admin() || cfg.owner_user_id == identity.user.id
}

fn validate_permission(
    state: &AppState,
    identity: &AuthIdentity,
    perm: PermissionProfile,
) -> Result<(), ImApiError> {
    if perm == PermissionProfile::Full && !state.config.solo_mode && !identity.is_admin() {
        return Err(ImApiError::forbidden(
            "only admins can assign full permission profile to an IM channel",
        ));
    }
    Ok(())
}

fn map_rpc_err_to_im(err: RpcError) -> ImApiError {
    match err.code {
        rpc_error_codes::PERMISSION_DENIED => ImApiError::forbidden(err.message),
        rpc_error_codes::INVALID_PARAMS | rpc_error_codes::INVALID_REQUEST => {
            ImApiError::bad_request(err.message)
        }
        rpc_error_codes::NOT_FOUND => ImApiError::not_found(err.message),
        _ => ImApiError::internal(err.message),
    }
}

/// Resolve and authorize an IM channel's `workspace_root` for `identity`.
///
/// In multi-user mode, non-admins default to their personal workspace (never the host
/// `default_workspace`) and may only bind directories inside their personal workspace or
/// a team workspace where they hold a writable (`owner` or `editor`) seat.
pub(crate) fn resolve_im_workspace_root(
    state: &AppState,
    identity: &AuthIdentity,
    requested: Option<&str>,
    create_personal_if_default: bool,
) -> Result<(String, Option<String>), ImApiError> {
    if state.config.solo_mode || identity.is_admin() {
        let ws = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| state.config.default_workspace.to_string_lossy().to_string());
        return Ok((ws, None));
    }
    let (ws, resolved_tws) = crate::rpc::resolve_non_admin_workspace_root(
        state,
        identity,
        requested,
        create_personal_if_default,
    )
    .map_err(map_rpc_err_to_im)?;
    if let Some(ref tws) = resolved_tws {
        match state
            .store
            .effective_grant_for_user(identity.team_actor(), tws)
            .map_err(|e| map_rpc_err_to_im(crate::rpc::map_team_err(e)))?
        {
            Some(g) if g.seat.can_write() => {}
            Some(_) => {
                return Err(ImApiError::forbidden(
                    "reviewer seat is read-only; editor or owner seat required",
                ));
            }
            None => return Err(ImApiError::forbidden("no access to team workspace")),
        }
    }
    Ok((ws, resolved_tws))
}

/// Validate a custom IM `api_base_url` against SSRF targets and URL smuggling.
pub(crate) fn validate_im_api_base_url(raw: &str, allow_private: bool) -> Result<String, String> {
    let parsed = crate::mcp::validate_http_url_static(raw, allow_private)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("IM api_base_url must not contain embedded credentials".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("IM api_base_url must not contain query parameters or fragments".into());
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// `GET /api/im/channels` — list configured IM channels visible to the authenticated user.
pub async fn list_channels(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
) -> Json<Value> {
    let channels: Vec<ImChannelView> = state
        .im
        .store
        .list_all()
        .into_iter()
        .filter(|c| can_manage_channel(&identity, c))
        .map(|c| {
            let stats = state.im.store.stats_for(&c.id);
            c.to_view(stats)
        })
        .collect();
    Json(json!({ "channels": channels }))
}

#[derive(Debug, Deserialize)]
pub struct CreateChannelRequest {
    pub provider: ImProvider,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub permission_profile: Option<PermissionProfile>,
    #[serde(default = "default_true")]
    pub require_mention_in_groups: bool,
    #[serde(default)]
    pub polling_enabled: Option<bool>,
    #[serde(default)]
    pub allowed_senders: Vec<String>,
    #[serde(default)]
    pub credentials: ImCredentials,
}

fn default_true() -> bool {
    true
}

/// `POST /api/im/channels` — register a new native IM channel.
pub async fn create_channel(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Json(req): Json<CreateChannelRequest>,
) -> Result<(StatusCode, Json<Value>), ImApiError> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ImApiError::bad_request("`name` is required"));
    }
    let permission_profile = req.permission_profile.unwrap_or(PermissionProfile::Sandbox);
    validate_permission(&state, &identity, permission_profile)?;

    let (workspace_root, _) =
        resolve_im_workspace_root(&state, &identity, req.workspace_root.as_deref(), true)?;
    let now = store::now_unix_secs();
    let polling_enabled = req
        .polling_enabled
        .unwrap_or(req.provider == ImProvider::Telegram);
    let mut credentials = ImCredentials::default();
    credentials.merge_patch(req.credentials);
    if let Some(ref raw_url) = credentials.api_base_url {
        let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
        let normalized =
            validate_im_api_base_url(raw_url, allow_private).map_err(ImApiError::bad_request)?;
        credentials.api_base_url = Some(normalized);
    }

    let cfg = ImChannelConfig {
        id: store::new_channel_id(),
        owner_user_id: identity.user.id.clone(),
        profile_id: identity.user.id.clone(),
        provider: req.provider,
        name,
        enabled: req.enabled,
        workspace_root,
        permission_profile,
        require_mention_in_groups: req.require_mention_in_groups,
        polling_enabled,
        allowed_senders: req
            .allowed_senders
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        credentials,
        webhook_secret_path: store::new_webhook_secret(),
        created_at: now,
        updated_at: now,
    };

    let saved = state
        .im
        .store
        .insert(cfg)
        .map_err(|e| ImApiError::internal(e.to_string()))?;
    let view = saved.to_view(state.im.store.stats_for(&saved.id));
    Ok((StatusCode::CREATED, Json(json!({ "channel": view }))))
}

#[derive(Debug, Deserialize)]
pub struct UpdateChannelRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub permission_profile: Option<PermissionProfile>,
    #[serde(default)]
    pub require_mention_in_groups: Option<bool>,
    #[serde(default)]
    pub polling_enabled: Option<bool>,
    #[serde(default)]
    pub allowed_senders: Option<Vec<String>>,
    #[serde(default)]
    pub credentials: Option<ImCredentials>,
    #[serde(default)]
    pub rotate_webhook_secret: bool,
}

/// `PATCH /api/im/channels/{id}` — update channel config, credentials, or enabled state.
pub async fn update_channel(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(req): Json<UpdateChannelRequest>,
) -> Result<Json<Value>, ImApiError> {
    let Some(existing) = state.im.store.get(&id) else {
        return Err(ImApiError::not_found(format!("IM channel not found: {id}")));
    };
    if !can_manage_channel(&identity, &existing) {
        return Err(ImApiError::forbidden(
            "cannot modify another user's IM channel",
        ));
    }
    let owner_identity = if existing.owner_user_id == identity.user.id {
        identity.clone()
    } else {
        let Some(owner) = state
            .store
            .get_user(&existing.owner_user_id)
            .map_err(|e| ImApiError::internal(e.to_string()))?
        else {
            return Err(ImApiError::forbidden(
                "IM channel owner account no longer exists",
            ));
        };
        AuthIdentity {
            user: owner,
            is_admin_token: false,
            raw_token: None,
        }
    };
    if let Some(perm) = req.permission_profile {
        validate_permission(&state, &identity, perm)?;
        validate_permission(&state, &owner_identity, perm)?;
    }

    let resolved_workspace_root = if let Some(ws) = req
        .workspace_root
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(resolve_im_workspace_root(&state, &owner_identity, Some(ws), false)?.0)
    } else {
        None
    };

    let mut validated_credentials = req.credentials;
    if let Some(ref mut creds) = validated_credentials
        && let Some(ref raw_url) = creds.api_base_url
        && !raw_url.trim().is_empty()
    {
        let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
        let normalized =
            validate_im_api_base_url(raw_url, allow_private).map_err(ImApiError::bad_request)?;
        creds.api_base_url = Some(normalized);
    }

    let updated = state
        .im
        .store
        .update(&id, |cfg| {
            if let Some(name) = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cfg.name = name.to_string();
            }
            if let Some(enabled) = req.enabled {
                cfg.enabled = enabled;
            }
            if let Some(ws) = resolved_workspace_root.as_deref() {
                cfg.workspace_root = ws.to_string();
            }
            if let Some(perm) = req.permission_profile {
                cfg.permission_profile = perm;
            }
            if let Some(req_mention) = req.require_mention_in_groups {
                cfg.require_mention_in_groups = req_mention;
            }
            if let Some(polling) = req.polling_enabled {
                cfg.polling_enabled = polling;
            }
            if let Some(senders) = req.allowed_senders {
                cfg.allowed_senders = senders
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(creds) = validated_credentials {
                cfg.credentials.merge_patch(creds);
            }
            if req.rotate_webhook_secret {
                cfg.webhook_secret_path = store::new_webhook_secret();
            }
        })
        .map_err(|e| ImApiError::internal(e.to_string()))?
        .ok_or_else(|| ImApiError::not_found(format!("IM channel not found: {id}")))?;

    let view = updated.to_view(state.im.store.stats_for(&updated.id));
    Ok(Json(json!({ "channel": view })))
}

/// `DELETE /api/im/channels/{id}` — remove a channel configuration.
pub async fn delete_channel(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ImApiError> {
    let Some(existing) = state.im.store.get(&id) else {
        return Err(ImApiError::not_found(format!("IM channel not found: {id}")));
    };
    if !can_manage_channel(&identity, &existing) {
        return Err(ImApiError::forbidden(
            "cannot delete another user's IM channel",
        ));
    }
    let deleted = state
        .im
        .store
        .delete(&id)
        .map_err(|e| ImApiError::internal(e.to_string()))?;
    if !deleted {
        return Err(ImApiError::not_found(format!("IM channel not found: {id}")));
    }
    Ok(Json(json!({ "ok": true, "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct TestChannelRequest {
    pub message: String,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub send_outbound: bool,
}

/// `POST /api/im/channels/{id}/test` — run a real Octos turn through the channel's bound
/// session and workspace to verify the bridge end-to-end.
pub async fn test_channel(
    State(state): State<Arc<AppState>>,
    axum::Extension(identity): axum::Extension<AuthIdentity>,
    Path(id): Path<String>,
    Json(req): Json<TestChannelRequest>,
) -> Result<Json<Value>, ImApiError> {
    let Some(cfg) = state.im.store.get(&id) else {
        return Err(ImApiError::not_found(format!("IM channel not found: {id}")));
    };
    if !can_manage_channel(&identity, &cfg) {
        return Err(ImApiError::forbidden(
            "cannot test another user's IM channel",
        ));
    }
    let text = req.message.trim().to_string();
    if text.is_empty() {
        return Err(ImApiError::bad_request("`message` is required"));
    }
    if !cfg.enabled {
        return Err(ImApiError::bad_request(
            "enable this IM channel before testing",
        ));
    }

    let inbound = InboundImMessage {
        event_id: format!("test_{}", Uuid::now_v7().simple()),
        chat_id: req
            .chat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("test-chat")
            .to_string(),
        chat_title: Some(format!("{} Test", cfg.name)),
        sender_id: identity.user.id.clone(),
        sender_name: req.sender_name.or_else(|| Some(identity.user.name.clone())),
        text,
        is_group: false,
        mentioned_bot: true,
        reply_to_message_id: None,
        thread_ts: None,
    };

    let res = bridge::dispatch_inbound_message(&state, &id, inbound, req.send_outbound)
        .await
        .map_err(|e| ImApiError::internal(e.to_string()))?
        .ok_or_else(|| ImApiError::bad_request("message was filtered by channel rules"))?;

    Ok(Json(json!({ "ok": true, "result": res })))
}

/// `GET /api/im/webhook/{id}/{secret}` — WeCom callback URL verification (`echostr`).
pub async fn webhook_verify(
    State(state): State<Arc<AppState>>,
    Path((id, secret)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ImApiError> {
    let Some(cfg) = state.im.store.get(&id) else {
        return Err(ImApiError::not_found("not found"));
    };
    if !crypto::ct_eq(&cfg.webhook_secret_path, &secret) {
        return Err(ImApiError::not_found("not found"));
    }
    if cfg.provider != ImProvider::Wecom {
        return Ok((StatusCode::OK, "ok").into_response());
    }
    let echostr = q.get("echostr").cloned().unwrap_or_default();
    if let Some(token) = cfg
        .credentials
        .verification_token
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let ts = q.get("timestamp").map(String::as_str).unwrap_or("");
        let nonce = q.get("nonce").map(String::as_str).unwrap_or("");
        let sig = q
            .get("msg_signature")
            .or_else(|| q.get("signature"))
            .map(String::as_str)
            .unwrap_or("");
        let ok = crypto::verify_wecom_signature(token, ts, nonce, Some(&echostr), sig)
            || crypto::verify_wecom_signature(token, ts, nonce, None, sig);
        if !ok {
            return Err(ImApiError::unauthorized("invalid WeCom signature"));
        }
    }
    Ok((StatusCode::OK, echostr).into_response())
}

/// `POST /api/im/webhook/{id}/{secret}` — signed public webhook entrypoint for Feishu,
/// Slack, Telegram, and WeCom. Returns `200 OK` immediately after verification and runs
/// the Octos turn asynchronously so IM platforms never time out waiting for LLM decoding.
pub async fn webhook_inbound(
    State(state): State<Arc<AppState>>,
    Path((id, secret)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ImApiError> {
    let Some(cfg) = state.im.store.get(&id) else {
        return Err(ImApiError::not_found("not found"));
    };
    if !crypto::ct_eq(&cfg.webhook_secret_path, &secret) {
        return Err(ImApiError::not_found("not found"));
    }

    match cfg.provider {
        ImProvider::Feishu => handle_feishu_webhook(state, cfg, headers, raw_body).await,
        ImProvider::Slack => handle_slack_webhook(state, cfg, headers, raw_body).await,
        ImProvider::Telegram => handle_telegram_webhook(state, cfg, headers, raw_body).await,
        ImProvider::Wecom => handle_wecom_webhook(state, cfg, q, raw_body).await,
    }
}

fn spawn_inbound(state: Arc<AppState>, channel_id: String, msg: InboundImMessage) {
    tokio::spawn(async move {
        if let Err(err) = bridge::dispatch_inbound_message(&state, &channel_id, msg, true).await {
            tracing::warn!(channel_id = %channel_id, error = %err, "IM webhook turn failed");
        }
    });
}

async fn handle_feishu_webhook(
    state: Arc<AppState>,
    cfg: ImChannelConfig,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ImApiError> {
    if let Some(encrypt_key) = cfg
        .credentials
        .encrypt_key
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let sig = headers
            .get("x-lark-signature")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ImApiError::unauthorized("missing Feishu signature"))?;
        let ts = headers
            .get("x-lark-request-timestamp")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let nonce = headers
            .get("x-lark-request-nonce")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !crypto::verify_feishu_signature(encrypt_key, ts, nonce, &raw_body, sig) {
            return Err(ImApiError::unauthorized("invalid Feishu signature"));
        }
    }

    let payload: Value = serde_json::from_slice(&raw_body)
        .map_err(|_| ImApiError::bad_request("invalid Feishu JSON body"))?;

    if let Some(expected_tok) = cfg
        .credentials
        .verification_token
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let actual_tok = payload
            .pointer("/header/token")
            .or_else(|| payload.get("token"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !crypto::ct_eq(expected_tok, actual_tok) {
            return Err(ImApiError::unauthorized(
                "invalid Feishu verification token",
            ));
        }
    }

    // Feishu URL verification challenge
    if payload.get("type").and_then(Value::as_str) == Some("url_verification") {
        let challenge = payload
            .get("challenge")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(Json(json!({ "challenge": challenge })).into_response());
    }

    if !cfg.enabled {
        return Ok(Json(json!({ "ok": true, "ignored": "disabled" })).into_response());
    }

    if payload
        .pointer("/header/event_type")
        .and_then(Value::as_str)
        == Some("im.message.receive_v1")
        && let Some(msg) = parse_feishu_message(&payload)
    {
        spawn_inbound(state, cfg.id, msg);
    }

    Ok(Json(json!({ "ok": true })).into_response())
}

fn parse_feishu_message(payload: &Value) -> Option<InboundImMessage> {
    if payload
        .pointer("/event/sender/sender_type")
        .and_then(Value::as_str)
        == Some("app")
    {
        return None;
    }
    let event_id = payload
        .pointer("/header/event_id")
        .or_else(|| payload.pointer("/event/message/message_id"))
        .and_then(Value::as_str)?
        .to_string();
    let msg_obj = payload.pointer("/event/message")?;
    if msg_obj.get("message_type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    let raw_content = msg_obj.get("content").and_then(Value::as_str)?;
    let parsed_content: Value = serde_json::from_str(raw_content).ok()?;
    let mut text = parsed_content
        .get("text")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    // Strip Feishu `@_user_1` placeholders cleanly
    if let Some(mentions) = msg_obj.get("mentions").and_then(Value::as_array) {
        for m in mentions {
            if let Some(key) = m.get("key").and_then(Value::as_str) {
                text = text.replace(key, "").trim().to_string();
            }
        }
    }
    if text.is_empty() {
        return None;
    }

    let chat_id = msg_obj.get("chat_id").and_then(Value::as_str)?.to_string();
    let chat_type = msg_obj
        .get("chat_type")
        .and_then(Value::as_str)
        .unwrap_or("p2p");
    let is_group = chat_type != "p2p";
    let mentioned_bot = !is_group
        || msg_obj
            .get("mentions")
            .and_then(Value::as_array)
            .is_some_and(|m| !m.is_empty());
    let sender_id = payload
        .pointer("/event/sender/sender_id/open_id")
        .or_else(|| payload.pointer("/event/sender/sender_id/user_id"))
        .and_then(Value::as_str)
        .unwrap_or("feishu_user")
        .to_string();
    let message_id = msg_obj
        .get("message_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    Some(InboundImMessage {
        event_id,
        chat_id,
        chat_title: None,
        sender_id,
        sender_name: None,
        text,
        is_group,
        mentioned_bot,
        reply_to_message_id: message_id,
        thread_ts: None,
    })
}

async fn handle_slack_webhook(
    state: Arc<AppState>,
    cfg: ImChannelConfig,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ImApiError> {
    if let Some(signing_secret) = cfg
        .credentials
        .signing_secret
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let ts = headers
            .get("x-slack-request-timestamp")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let sig = headers
            .get("x-slack-signature")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let now = store::now_unix_secs() as i64;
        if !crypto::verify_slack_signature(signing_secret, ts, &raw_body, sig, now) {
            return Err(ImApiError::unauthorized("invalid Slack signature"));
        }
    }

    let payload: Value = serde_json::from_slice(&raw_body)
        .map_err(|_| ImApiError::bad_request("invalid Slack JSON body"))?;

    if payload.get("type").and_then(Value::as_str) == Some("url_verification") {
        let challenge = payload
            .get("challenge")
            .and_then(Value::as_str)
            .unwrap_or("");
        return Ok(Json(json!({ "challenge": challenge })).into_response());
    }

    if !cfg.enabled {
        return Ok(Json(json!({ "ok": true, "ignored": "disabled" })).into_response());
    }

    if payload.get("type").and_then(Value::as_str) == Some("event_callback")
        && let Some(msg) = parse_slack_event(&payload)
    {
        spawn_inbound(state, cfg.id, msg);
    }

    Ok(Json(json!({ "ok": true })).into_response())
}

fn parse_slack_event(payload: &Value) -> Option<InboundImMessage> {
    let event = payload.get("event")?;
    if event.get("bot_id").is_some() || event.get("subtype").is_some() {
        return None;
    }
    let event_type = event.get("type").and_then(Value::as_str)?;
    if event_type != "message" && event_type != "app_mention" {
        return None;
    }
    let raw_text = event.get("text").and_then(Value::as_str)?.trim();
    // Strip leading Slack `<@U...>` mention token cleanly
    let text = strip_slack_mention(raw_text);
    if text.is_empty() {
        return None;
    }
    let channel = event.get("channel").and_then(Value::as_str)?.to_string();
    let channel_type = event
        .get("channel_type")
        .and_then(Value::as_str)
        .unwrap_or("channel");
    let is_group = channel_type != "im";
    let mentioned_bot = event_type == "app_mention" || !is_group;
    let sender_id = event
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or("slack_user")
        .to_string();
    let event_id = payload
        .get("event_id")
        .or_else(|| event.get("client_msg_id"))
        .or_else(|| event.get("ts"))
        .and_then(Value::as_str)?
        .to_string();
    let ts = event
        .get("ts")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let thread_ts = event
        .get("thread_ts")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| ts.clone());

    Some(InboundImMessage {
        event_id,
        chat_id: channel,
        chat_title: None,
        sender_id,
        sender_name: None,
        text,
        is_group,
        mentioned_bot,
        reply_to_message_id: ts,
        thread_ts,
    })
}

fn strip_slack_mention(raw: &str) -> String {
    let mut s = raw.trim();
    while s.starts_with("<@") {
        if let Some(close) = s.find('>') {
            s = s[close + 1..].trim();
        } else {
            break;
        }
    }
    s.to_string()
}

async fn handle_telegram_webhook(
    state: Arc<AppState>,
    cfg: ImChannelConfig,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ImApiError> {
    if let Some(expected) = cfg
        .credentials
        .verification_token
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let actual = headers
            .get("x-telegram-bot-api-secret-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !crypto::ct_eq(expected, actual) {
            return Err(ImApiError::unauthorized(
                "invalid Telegram webhook secret token",
            ));
        }
    }

    let payload: Value = serde_json::from_slice(&raw_body)
        .map_err(|_| ImApiError::bad_request("invalid Telegram JSON body"))?;

    if cfg.enabled
        && let Some(msg) = bridge::parse_telegram_update(&payload)
    {
        spawn_inbound(state, cfg.id, msg);
    }

    Ok(Json(json!({ "ok": true })).into_response())
}

async fn handle_wecom_webhook(
    state: Arc<AppState>,
    cfg: ImChannelConfig,
    q: HashMap<String, String>,
    raw_body: Bytes,
) -> Result<Response, ImApiError> {
    if let Some(token) = cfg
        .credentials
        .verification_token
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        let ts = q.get("timestamp").map(String::as_str).unwrap_or("");
        let nonce = q.get("nonce").map(String::as_str).unwrap_or("");
        let sig = q
            .get("msg_signature")
            .or_else(|| q.get("signature"))
            .map(String::as_str)
            .unwrap_or("");
        if !crypto::verify_wecom_signature(token, ts, nonce, None, sig) {
            return Err(ImApiError::unauthorized("invalid WeCom signature"));
        }
    }

    if !cfg.enabled {
        return Ok(Json(json!({ "ok": true, "ignored": "disabled" })).into_response());
    }

    // Support both JSON bridge payloads (enterprise relay) and plaintext XML callbacks.
    let parsed = if let Ok(v) = serde_json::from_slice::<Value>(&raw_body) {
        let text = v
            .pointer("/text/content")
            .or_else(|| v.get("content"))
            .or_else(|| v.get("Content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        text.map(|text| InboundImMessage {
            event_id: v
                .get("msgid")
                .or_else(|| v.get("MsgId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("wc_{}", Uuid::now_v7().simple())),
            chat_id: v
                .get("chatid")
                .or_else(|| v.get("FromUserName"))
                .or_else(|| v.get("from"))
                .and_then(Value::as_str)
                .unwrap_or("wecom_dm")
                .to_string(),
            chat_title: None,
            sender_id: v
                .get("FromUserName")
                .or_else(|| v.get("from"))
                .and_then(Value::as_str)
                .unwrap_or("wecom_user")
                .to_string(),
            sender_name: None,
            text,
            is_group: v.get("chatid").is_some(),
            mentioned_bot: true,
            reply_to_message_id: None,
            thread_ts: None,
        })
    } else {
        let xml = String::from_utf8_lossy(&raw_body);
        extract_xml_tag(&xml, "Content").map(|text| {
            let sender =
                extract_xml_tag(&xml, "FromUserName").unwrap_or_else(|| "wecom_user".to_string());
            let msg_id = extract_xml_tag(&xml, "MsgId")
                .unwrap_or_else(|| format!("wc_{}", Uuid::now_v7().simple()));
            InboundImMessage {
                event_id: msg_id,
                chat_id: sender.clone(),
                chat_title: None,
                sender_id: sender,
                sender_name: None,
                text,
                is_group: false,
                mentioned_bot: true,
                reply_to_message_id: None,
                thread_ts: None,
            }
        })
    };

    if let Some(msg) = parsed {
        spawn_inbound(state, cfg.id, msg);
    }
    Ok((StatusCode::OK, "success").into_response())
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = xml[start..end].trim();
    let inner = raw
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(raw)
        .trim();
    (!inner.is_empty()).then(|| inner.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::StubTurnBackend;
    use crate::{ServerConfig, build_router};
    use axum::body::Body;
    use axum::http::Request;
    use octos_store::Store;
    use octos_ui_protocol::UserRole;
    use tower::ServiceExt;

    fn test_app(solo_mode: bool) -> (tempfile::TempDir, Arc<AppState>, axum::Router) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let backend = Arc::new(StubTurnBackend::new());
        let mut cfg = ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            solo_mode,
            dir.path().to_path_buf(),
        );
        cfg.allow_missing_connect_info_for_tests = true;
        let state = AppState::new(cfg, store, backend);
        let router = build_router(state.clone());
        (dir, state, router)
    }

    fn auth_cookie(state: &AppState, user_id: &str, role: UserRole) -> String {
        let email = format!("{user_id}@octos.test");
        let user = state.store.create_user(&email, user_id, role).unwrap();
        let token = state
            .store
            .create_auth_session(&user.id, role, false, 3600)
            .unwrap();
        format!("octos_session={token}")
    }

    #[tokio::test]
    async fn channel_crud_rbac_and_webhook_verification() {
        let (_dir, state, app) = test_app(false);
        let admin_cookie = auth_cookie(&state, "admin1", UserRole::Admin);
        let member_cookie = auth_cookie(&state, "member1", UserRole::User);

        // Non-admin cannot create a Full-permission IM channel
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/im/channels")
                    .header("cookie", &member_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "provider": "feishu",
                            "name": "Blocked Full Bot",
                            "permission_profile": "full"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Admin creates a Feishu channel with verification token
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/im/channels")
                    .header("cookie", &admin_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "provider": "feishu",
                            "name": "飞书研发助理",
                            "credentials": {
                                "app_id": "cli_test",
                                "app_secret": "sec_123",
                                "verification_token": "tok_feishu_ok"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(res.into_body(), 1024 * 64)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&body).unwrap();
        let cid = created["channel"]["id"].as_str().unwrap().to_string();
        let webhook_path = created["channel"]["webhook_path"]
            .as_str()
            .unwrap()
            .to_string();
        // Secret must never be echoed back
        assert_eq!(created["channel"]["credentials"]["has_app_secret"], true);
        assert!(
            created["channel"]["credentials"]
                .get("app_secret")
                .is_none()
        );

        // Non-owner cannot delete admin's channel
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/im/channels/{cid}"))
                    .header("cookie", &member_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Feishu url_verification with WRONG token is rejected (401)
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&webhook_path)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "type": "url_verification",
                            "token": "wrong_tok",
                            "challenge": "ch_123"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Feishu url_verification with CORRECT token echoes challenge
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&webhook_path)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "type": "url_verification",
                            "token": "tok_feishu_ok",
                            "challenge": "ch_123"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let ch_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ch_body["challenge"], "ch_123");

        // Test-turn endpoint executes a real turn & creates a bound session
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/im/channels/{cid}/test"))
                    .header("cookie", &admin_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "message": "帮我总结今天进展", "send_outbound": false })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let test_val: Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        let reply = test_val["result"]["reply"].as_str().unwrap();
        assert!(reply.contains("帮我总结今天进展"), "reply was: {reply}");
        assert!(
            test_val["result"]["session_id"]
                .as_str()
                .unwrap()
                .starts_with("im-feishu-")
        );
    }

    #[tokio::test]
    async fn slack_and_wecom_webhook_signature_gates() {
        let (_dir, state, app) = test_app(true);
        let admin_cookie = auth_cookie(&state, "solo_admin", UserRole::Admin);

        // Slack channel with signing_secret
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/im/channels")
                    .header("cookie", &admin_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "provider": "slack",
                            "name": "Ops Slack",
                            "credentials": { "signing_secret": "slack_sec_abc" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        let webhook_path = created["channel"]["webhook_path"].as_str().unwrap();

        let payload = json!({ "type": "url_verification", "challenge": "slk_ok" }).to_string();
        let now = store::now_unix_secs().to_string();
        let base = format!("v0:{now}:{payload}");
        let valid_sig = format!(
            "v0={}",
            crypto::hex_lower(&crypto::hmac_sha256(b"slack_sec_abc", base.as_bytes()))
        );

        // Missing signature rejected
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(webhook_path)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Valid HMAC-SHA256 signature accepted
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(webhook_path)
                    .header("content-type", "application/json")
                    .header("x-slack-request-timestamp", &now)
                    .header("x-slack-signature", &valid_sig)
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let val: Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(val["challenge"], "slk_ok");
    }

    #[tokio::test]
    async fn non_admin_workspace_isolation_ssrf_feishu_fail_closed_and_encrypted_store() {
        let (dir, state, app) = test_app(false);
        let member_cookie = auth_cookie(&state, "alice", UserRole::User);
        let alice = state
            .store
            .get_user_by_email("alice@octos.test")
            .unwrap()
            .unwrap();
        let alice_personal = state.store.personal_workspace_dir(&alice.id).unwrap();

        // 1. Non-admin creating a channel without workspace_root is confined to personal workspace
        // (never the server default_workspace / data_dir), and secrets are encrypted at rest.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/im/channels")
                    .header("cookie", &member_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "provider": "feishu",
                            "name": "Alice Feishu",
                            "credentials": {
                                "app_id": "cli_alice",
                                "app_secret": "super_secret_feishu_value",
                                "encrypt_key": "feishu_enc_key_999"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let created: Value = serde_json::from_slice(
            &axum::body::to_bytes(res.into_body(), 1024 * 64)
                .await
                .unwrap(),
        )
        .unwrap();
        let cid = created["channel"]["id"].as_str().unwrap().to_string();
        let webhook_path = created["channel"]["webhook_path"]
            .as_str()
            .unwrap()
            .to_string();
        let bound_ws = created["channel"]["workspace_root"].as_str().unwrap();
        assert_eq!(
            std::fs::canonicalize(bound_ws).unwrap(),
            std::fs::canonicalize(&alice_personal).unwrap()
        );
        assert_ne!(
            std::fs::canonicalize(bound_ws).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );

        // Verify secrets and webhook_secret_path are AES-256-GCM encrypted on disk.
        let raw_json = std::fs::read_to_string(dir.path().join("im_channels.json")).unwrap();
        assert!(!raw_json.contains("super_secret_feishu_value"));
        assert!(!raw_json.contains("feishu_enc_key_999"));
        let webhook_secret = webhook_path.rsplit('/').next().unwrap();
        assert!(!raw_json.contains(webhook_secret));
        assert!(raw_json.contains("enc:v1:"));

        // 2. Non-admin cannot bind <data_dir> / host root on POST or PATCH.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/im/channels")
                    .header("cookie", &member_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "provider": "feishu",
                            "name": "Escape Attempt",
                            "workspace_root": dir.path().to_string_lossy()
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/im/channels/{cid}"))
                    .header("cookie", &member_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspace_root": dir.path().to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // 3. Feishu encrypt_key MUST fail closed (401) when x-lark-signature header is omitted.
        let body_str = json!({
            "type": "url_verification",
            "challenge": "ch_signed_only"
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&webhook_path)
                    .header("content-type", "application/json")
                    .body(Body::from(body_str.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // Valid X-Lark-Signature succeeds.
        use sha2::{Digest, Sha256};
        let ts = "1700000001";
        let nonce = "nonce_ok";
        let mut hasher = Sha256::new();
        hasher.update(ts.as_bytes());
        hasher.update(nonce.as_bytes());
        hasher.update(b"feishu_enc_key_999");
        hasher.update(body_str.as_bytes());
        let valid_sig = crypto::hex_lower(&hasher.finalize());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&webhook_path)
                    .header("content-type", "application/json")
                    .header("x-lark-request-timestamp", ts)
                    .header("x-lark-request-nonce", nonce)
                    .header("x-lark-signature", valid_sig)
                    .body(Body::from(body_str))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // 4. SSRF api_base_url rejected on POST and PATCH in multi-user mode (including
        // obfuscated / multi-trailing-dot IPv4 forms).
        for bad_url in [
            "http://169.254.169.254/latest/meta-data",
            "http://2852039166../",
            "http://127.1../",
            "http://0x7f000001../",
            "http://127.0.0.1:8080",
            "http://localhost:9000",
            "https://user:pass@open.feishu.cn",
            "https://open.feishu.cn?inject=1",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/im/channels")
                        .header("cookie", &member_cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "provider": "telegram",
                                "name": "SSRF Bot",
                                "credentials": {
                                    "bot_token": "tok_123",
                                    "api_base_url": bad_url
                                }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for POST api_base_url={bad_url}"
            );

            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri(format!("/api/im/channels/{cid}"))
                        .header("cookie", &member_cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "credentials": { "api_base_url": bad_url }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for PATCH api_base_url={bad_url}"
            );
        }

        // 5. Defense-in-depth: a pre-existing/legacy channel pointing at <data_dir> is blocked at dispatch.
        state
            .im
            .store
            .update(&cid, |cfg| {
                cfg.workspace_root = dir.path().to_string_lossy().to_string();
            })
            .unwrap();
        let dispatch_err = bridge::dispatch_inbound_message(
            &state,
            &cid,
            InboundImMessage {
                event_id: "evt_legacy_escape".to_string(),
                chat_id: "chat_1".to_string(),
                chat_title: None,
                sender_id: alice.id.clone(),
                sender_name: Some("alice".to_string()),
                text: "read master.key".to_string(),
                is_group: false,
                mentioned_bot: true,
                reply_to_message_id: None,
                thread_ts: None,
            },
            false,
        )
        .await;
        assert!(
            dispatch_err.is_err(),
            "legacy unauthorized workspace_root must be rejected at dispatch"
        );

        // 6. Runtime outbound SSRF check blocks private/loopback URLs even if persisted directly,
        // and never leaks bot_token in the error message.
        let mut ssrf_cfg = state.im.store.get(&cid).unwrap();
        ssrf_cfg.provider = ImProvider::Telegram;
        ssrf_cfg.credentials.bot_token = Some("tg_secret_token_do_not_leak".to_string());
        ssrf_cfg.credentials.api_base_url = Some("http://127.0.0.1:9".to_string());
        let reply_err = bridge::send_platform_reply(
            &ssrf_cfg,
            &InboundImMessage {
                event_id: "evt_ssrf".to_string(),
                chat_id: "chat_1".to_string(),
                chat_title: None,
                sender_id: alice.id.clone(),
                sender_name: None,
                text: "hi".to_string(),
                is_group: false,
                mentioned_bot: true,
                reply_to_message_id: None,
                thread_ts: None,
            },
            "hello",
            false,
        )
        .await
        .unwrap_err();
        let err_msg = reply_err.to_string();
        assert!(
            err_msg.contains("disallowed IP") || err_msg.contains("not allowed"),
            "unexpected SSRF error: {err_msg}"
        );
        assert!(!err_msg.contains("tg_secret_token_do_not_leak"));

        // 7. Changing a channel's workspace_root never reuses a stale session bound to the old
        // workspace (preventing revoked team workspace reuse and cross-tenant event leaks).
        let alt_ws = alice_personal.join("project-b");
        std::fs::create_dir_all(&alt_ws).unwrap();
        state
            .im
            .store
            .update(&cid, |cfg| {
                cfg.workspace_root = alice_personal.to_string_lossy().to_string();
            })
            .unwrap();
        let first = bridge::dispatch_inbound_message(
            &state,
            &cid,
            InboundImMessage {
                event_id: "evt_ws_1".to_string(),
                chat_id: "shared-chat".to_string(),
                chat_title: None,
                sender_id: alice.id.clone(),
                sender_name: Some("alice".to_string()),
                text: "turn in ws 1".to_string(),
                is_group: false,
                mentioned_bot: true,
                reply_to_message_id: None,
                thread_ts: None,
            },
            false,
        )
        .await
        .unwrap()
        .unwrap();

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/im/channels/{cid}"))
                    .header("cookie", &member_cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "workspace_root": alt_ws.to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let second = bridge::dispatch_inbound_message(
            &state,
            &cid,
            InboundImMessage {
                event_id: "evt_ws_2".to_string(),
                chat_id: "shared-chat".to_string(),
                chat_title: None,
                sender_id: alice.id.clone(),
                sender_name: Some("alice".to_string()),
                text: "turn in ws 2".to_string(),
                is_group: false,
                mentioned_bot: true,
                reply_to_message_id: None,
                thread_ts: None,
            },
            false,
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(
            first.session_id, second.session_id,
            "workspace change must open a scoped session instead of reusing stale workspace"
        );
        let second_sess = state
            .store
            .get_session(&second.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::canonicalize(&second_sess.workspace_root).unwrap(),
            std::fs::canonicalize(&alt_ws).unwrap()
        );
    }
}

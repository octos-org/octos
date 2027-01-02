//! Model-visible scheduled task / Goal management tools (`goal_create`, `goal_list`,
//! `goal_update`, `goal_delete`) allowing users to create and manage recurring cron or
//! interval tasks naturally from Web chat, Feishu, Telegram, or WeChat — with automatic
//! IM delivery binding and full owner/team RBAC enforcement.

use std::path::{Path, PathBuf};
use std::sync::Weak;

use async_trait::async_trait;
use chrono::{Local, Utc};
use octos_harness::{Block, Output, ToolCall, ToolSpec, Tools};
use octos_ui_protocol::{
    GoalCreateParams, GoalIdParams, GoalListParams, GoalRecord, GoalStatus, GoalTrigger,
    GoalUpdateParams, PermissionProfile, UserRole,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::auth::{AuthIdentity, SOLO_USER_EMAIL, SOLO_USER_ID};
use crate::goal::{
    handle_goal_create_with_permission_cap, handle_goal_delete, handle_goal_list,
    handle_goal_update,
};
use crate::im::can_manage_channel;

pub const GOAL_TOOL_NAMES: &[&str] = &["goal_create", "goal_list", "goal_update", "goal_delete"];

pub struct GoalTools {
    pub state: Weak<AppState>,
    pub session_id: String,
    pub actor_user_id: String,
    pub workspace_root: PathBuf,
    pub session_permission: PermissionProfile,
}

fn permission_rank(p: PermissionProfile) -> u8 {
    match p {
        PermissionProfile::ReadOnly => 0,
        PermissionProfile::Sandbox => 1,
        PermissionProfile::Full => 2,
    }
}

fn same_workspace(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn goal_in_turn_scope(
    state: &AppState,
    turn_workspace: &Path,
    turn_permission: PermissionProfile,
    origin_channel_id: Option<&str>,
    goal: &GoalRecord,
) -> bool {
    if !same_workspace(Path::new(&goal.workspace_root), turn_workspace) {
        return false;
    }
    let Some(sess) = state.store.get_session(&goal.session_id).ok().flatten() else {
        return false;
    };
    if permission_rank(sess.permission_profile) > permission_rank(turn_permission) {
        return false;
    }
    if let Some(origin_ch) = origin_channel_id
        && let Some(delivery_ch) = goal.delivery_channel_id.as_deref()
        && delivery_ch != origin_ch
    {
        return false;
    }
    true
}

fn spec(name: &str, description: &str, required: &[&str], properties: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }),
    }
}

fn json_ok(val: Value) -> Output {
    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
    Output {
        content: vec![Block::Text { text }],
        is_error: false,
    }
}

fn json_err(msg: impl Into<String>) -> Output {
    Output {
        content: vec![Block::Text { text: msg.into() }],
        is_error: true,
    }
}

fn resolve_actor_identity(state: &AppState, actor_user_id: &str) -> Result<AuthIdentity, String> {
    if let Ok(Some(user)) = state.store.get_user(actor_user_id) {
        return Ok(AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        });
    }
    if state.config.solo_mode && actor_user_id == SOLO_USER_ID {
        let user = state
            .store
            .ensure_user_with_id(
                SOLO_USER_ID,
                SOLO_USER_EMAIL,
                "Local Owner",
                UserRole::Admin,
            )
            .map_err(|e| format!("failed to resolve solo user: {e}"))?;
        return Ok(AuthIdentity {
            user,
            is_admin_token: false,
            raw_token: None,
        });
    }
    Err(format!("actor user not found: {actor_user_id}"))
}

fn parse_status(raw: &str) -> Result<GoalStatus, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "resume" | "enabled" => Ok(GoalStatus::Active),
        "paused" | "pause" => Ok(GoalStatus::Paused),
        "cancelled" | "canceled" | "cancel" => Ok(GoalStatus::Cancelled),
        "completed" | "complete" => Ok(GoalStatus::Completed),
        other => Err(format!(
            "invalid status `{other}`; expected one of: active, paused, cancelled, completed"
        )),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    })
}

fn visible_im_channels_summary(
    state: &AppState,
    identity: &AuthIdentity,
    origin_channel_id: Option<&str>,
) -> Vec<Value> {
    state
        .im
        .store
        .list_all()
        .into_iter()
        .filter(|ch| {
            ch.enabled
                && can_manage_channel(identity, ch)
                && origin_channel_id.is_none_or(|origin| ch.id == origin)
        })
        .map(|ch| {
            let chats: Vec<Value> = ch
                .recent_chats
                .iter()
                .take(5)
                .map(|rc| {
                    json!({
                        "chat_id": rc.chat_id,
                        "title": rc.title,
                        "last_sender_name": rc.last_sender_name,
                    })
                })
                .collect();
            json!({
                "channel_id": ch.id,
                "name": ch.name,
                "provider": ch.provider.as_str(),
                "recent_chats": chats,
            })
        })
        .collect()
}

#[async_trait]
impl Tools for GoalTools {
    fn specs(&self) -> Vec<ToolSpec> {
        let now_local = Local::now().format("%Y-%m-%d %H:%M %:z");
        let now_utc = Utc::now().format("%Y-%m-%d %H:%M UTC");
        let create_desc = format!(
            "Create a scheduled or recurring autonomous task (Goal / Cron job) that runs on a schedule and can automatically deliver results and files to an IM chat (Feishu, Telegram, or WeChat). \
             `cron_expr` uses 5-field cron (`min hour dom month dow`) evaluated in `timezone` (IANA name such as `America/Los_Angeles` or `Asia/Shanghai`, defaults to `UTC`). Prefer passing `timezone` with local wall-clock time so daylight saving time (DST) shifts automatically! Current server time is {now_local} ({now_utc}). \
             For ongoing recurring schedules (e.g. daily briefing), set `max_turns` high (e.g. 365) so it does not stop after 10 runs, and do NOT tell the prompt to emit `GOAL_COMPLETE`. \
             When called from an IM chat (Feishu/Telegram/WeChat), `deliver_to_im` defaults to true and automatically targets the current chat. When called from Web chat and the user asks to push to IM, call `goal_list` first to discover enabled IM channel IDs."
        );

        vec![
            spec(
                "goal_create",
                &create_desc,
                &["title", "prompt"],
                json!({
                    "title": { "type": "string", "description": "Short descriptive title for the scheduled task" },
                    "prompt": { "type": "string", "description": "Self-contained instructions executed on each scheduled run" },
                    "cron_expr": { "type": "string", "description": "Optional 5-field cron expression (min hour dom month dow) in `timezone` (or UTC if omitted), e.g. '20 10 * * *' with timezone 'America/Los_Angeles'" },
                    "timezone": { "type": "string", "description": "Optional IANA timezone for cron_expr (e.g. 'America/Los_Angeles', 'Asia/Shanghai', 'UTC'). Automatically handles DST." },
                    "interval_minutes": { "type": "integer", "minimum": 1, "description": "Optional fixed interval in minutes (alternative to cron_expr, or polling cadence for mcp_poll/calendar_upcoming triggers)" },
                    "trigger": {
                        "type": "object",
                        "description": "Optional event-driven proactive trigger. Supported kinds: `{ \"kind\": \"mcp_poll\", \"connector_id\": \"google-gmail-mcp\", \"tool_name\": \"list_messages\", \"arguments\": {...}, \"match_contains\": \"...\" }`, `{ \"kind\": \"calendar_upcoming\", \"connector_id\": \"google-calendar-mcp\", \"lead_mins\": 15 }`, `{ \"kind\": \"im_event\", \"channel_id\": \"...\", \"on_mention\": true, \"keywords\": [\"告警\"] }`, `{ \"kind\": \"webhook\", \"provider\": \"github\", \"event_filter\": [\"workflow_run.failure\"] }`, or `{ \"kind\": \"run_at\", \"at_ms\": 1790000000000 }`."
                    },
                    "max_turns": { "type": "integer", "minimum": 1, "description": "Maximum number of scheduled runs before completion (default 10; use e.g. 365 for recurring daily jobs)" },
                    "deliver_to_im": { "type": "boolean", "description": "Whether to deliver results to the current IM conversation (defaults to true in IM chats, false in Web chat unless delivery_channel_id is provided)" },
                    "delivery_channel_id": { "type": "string", "description": "Optional explicit IM channel ID (from goal_list) to push results to" },
                    "delivery_chat_id": { "type": "string", "description": "Optional target IM chat ID (defaults to current IM chat or channel's latest active chat)" },
                    "run_now": { "type": "boolean", "description": "If true, also trigger an immediate first execution right away in the background" }
                }),
            ),
            spec(
                "goal_list",
                "List the user's scheduled tasks (Goals / Cron jobs) along with available enabled IM channels for delivery targeting and current IM chat context if inside an IM conversation.",
                &[],
                json!({
                    "status": { "type": "string", "description": "Optional filter: active, paused, completed, or cancelled" }
                }),
            ),
            spec(
                "goal_update",
                "Update, pause, resume, cancel, reschedule, or change IM delivery settings for an existing scheduled task (Goal).",
                &["goal_id"],
                json!({
                    "goal_id": { "type": "string", "description": "ID of the goal to update (from goal_list)" },
                    "title": { "type": "string" },
                    "prompt": { "type": "string" },
                    "status": { "type": "string", "description": "active, paused, cancelled, or completed" },
                    "cron_expr": { "type": "string", "description": "New 5-field cron expression (empty string clears cron)" },
                    "timezone": { "type": "string", "description": "New IANA timezone name (e.g. 'America/Los_Angeles', empty string clears to UTC)" },
                    "interval_minutes": { "type": "integer", "minimum": 0, "description": "New interval in minutes (0 clears interval)" },
                    "trigger": { "description": "Optional updated proactive trigger object (or null to clear trigger)" },
                    "max_turns": { "type": "integer", "minimum": 1 },
                    "delivery_channel_id": { "type": "string", "description": "New IM channel ID (empty string disables IM delivery)" },
                    "delivery_chat_id": { "type": "string", "description": "New IM chat ID (empty string uses latest active chat)" }
                }),
            ),
            spec(
                "goal_delete",
                "Permanently delete a scheduled task (Goal) by its goal_id.",
                &["goal_id"],
                json!({
                    "goal_id": { "type": "string", "description": "ID of the goal to delete" }
                }),
            ),
        ]
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        call.name == "goal_list"
    }

    async fn run(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        let Some(state) = self.state.upgrade() else {
            return json_err("server state is no longer available");
        };
        let identity = match resolve_actor_identity(&state, &self.actor_user_id) {
            Ok(id) => id,
            Err(err) => return json_err(err),
        };
        let current_origin =
            state
                .im
                .resolve_session_origin(&self.session_id)
                .filter(|(cid, _)| {
                    state
                        .im
                        .store
                        .get(cid)
                        .is_some_and(|ch| can_manage_channel(&identity, &ch))
                });
        let origin_channel_id = current_origin.as_ref().map(|(cid, _)| cid.as_str());

        match call.name.as_str() {
            "goal_list" => {
                let status = match str_arg(&call.arguments, "status") {
                    Some(raw) => match parse_status(raw) {
                        Ok(st) => Some(st),
                        Err(e) => return json_err(e),
                    },
                    None => None,
                };
                match handle_goal_list(
                    &state,
                    &identity,
                    GoalListParams {
                        profile_id: Some(identity.user.id.clone()),
                        status,
                    },
                )
                .await
                {
                    Ok(mut val) => {
                        if let Some(goals_val) = val.get_mut("goals")
                            && let Ok(goals) =
                                serde_json::from_value::<Vec<GoalRecord>>(goals_val.clone())
                        {
                            let scoped: Vec<GoalRecord> = goals
                                .into_iter()
                                .filter(|g| {
                                    goal_in_turn_scope(
                                        &state,
                                        &self.workspace_root,
                                        self.session_permission,
                                        origin_channel_id,
                                        g,
                                    )
                                })
                                .collect();
                            *goals_val = json!(scoped);
                        }
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert(
                                "server_time_local".into(),
                                json!(Local::now().to_rfc3339()),
                            );
                            obj.insert("server_time_utc".into(), json!(Utc::now().to_rfc3339()));
                            if let Some((cid, chat_id)) = current_origin.as_ref() {
                                obj.insert(
                                    "current_im_chat".into(),
                                    json!({ "channel_id": cid, "chat_id": chat_id }),
                                );
                            }
                            obj.insert(
                                "im_channels".into(),
                                json!(visible_im_channels_summary(
                                    &state,
                                    &identity,
                                    origin_channel_id
                                )),
                            );
                        }
                        json_ok(val)
                    }
                    Err(err) => json_err(err.message),
                }
            }
            "goal_create" => {
                let Some(title) = str_arg(&call.arguments, "title") else {
                    return json_err("missing required argument: title");
                };
                let Some(prompt) = str_arg(&call.arguments, "prompt") else {
                    return json_err("missing required argument: prompt");
                };
                let cron_expr = str_arg(&call.arguments, "cron_expr").map(ToOwned::to_owned);
                let timezone = str_arg(&call.arguments, "timezone").map(ToOwned::to_owned);
                let interval_secs = u64_arg(&call.arguments, "interval_minutes")
                    .filter(|&m| m > 0)
                    .map(|m| m.saturating_mul(60));
                let max_turns = u64_arg(&call.arguments, "max_turns")
                    .and_then(|v| u32::try_from(v).ok().filter(|&n| n > 0));

                let explicit_ch =
                    str_arg(&call.arguments, "delivery_channel_id").map(ToOwned::to_owned);
                let explicit_chat =
                    str_arg(&call.arguments, "delivery_chat_id").map(ToOwned::to_owned);
                let deliver_to_im = call
                    .arguments
                    .get("deliver_to_im")
                    .and_then(Value::as_bool)
                    .unwrap_or(current_origin.is_some() || explicit_ch.is_some());

                let (delivery_channel_id, delivery_chat_id) = if deliver_to_im {
                    if let Some(ch_id) = explicit_ch {
                        if let Some(origin_ch) = origin_channel_id
                            && ch_id != origin_ch
                        {
                            return json_err(
                                "forbidden: IM-originated sessions cannot bind goals to a different IM channel",
                            );
                        }
                        (Some(ch_id), explicit_chat)
                    } else if let Some((ch_id, chat_id)) = current_origin.clone() {
                        (Some(ch_id), explicit_chat.or(Some(chat_id)))
                    } else {
                        return json_err(
                            "deliver_to_im=true outside an IM chat requires delivery_channel_id; call goal_list first to see enabled im_channels",
                        );
                    }
                } else {
                    (None, None)
                };

                let current_team_ws = state
                    .store
                    .get_session(&self.session_id)
                    .ok()
                    .flatten()
                    .and_then(|s| s.team_workspace_id);
                let trigger: Option<GoalTrigger> = match call.arguments.get("trigger") {
                    None | Some(Value::Null) => None,
                    Some(val) => match serde_json::from_value::<GoalTrigger>(val.clone()) {
                        Ok(tr) => Some(tr),
                        Err(e) => return json_err(format!("invalid trigger: {e}")),
                    },
                };
                let params = GoalCreateParams {
                    title: title.to_string(),
                    prompt: prompt.to_string(),
                    profile_id: Some(identity.user.id.clone()),
                    workspace_root: if current_team_ws.is_some() {
                        None
                    } else {
                        Some(self.workspace_root.to_string_lossy().to_string())
                    },
                    team_workspace_id: current_team_ws,
                    session_id: None,
                    max_turns,
                    interval_secs,
                    cron_expr,
                    timezone,
                    trigger,
                    delivery_channel_id,
                    delivery_chat_id,
                };
                let run_now = call
                    .arguments
                    .get("run_now")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                match handle_goal_create_with_permission_cap(
                    &state,
                    &identity,
                    params,
                    Some(self.session_permission),
                )
                .await
                {
                    Ok(mut val) => {
                        if run_now
                            && let Some(gid) = val
                                .pointer("/goal/id")
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                        {
                            let started = state.goals.spawn_run_now(state.clone(), gid);
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("run_now_started".into(), json!(started));
                            }
                        }
                        json_ok(val)
                    }
                    Err(err) => json_err(err.message),
                }
            }
            "goal_update" => {
                let Some(goal_id) = str_arg(&call.arguments, "goal_id") else {
                    return json_err("missing required argument: goal_id");
                };
                let existing = match state.store.get_goal(goal_id) {
                    Ok(Some(g)) => g,
                    Ok(None) => return json_err(format!("goal not found: {goal_id}")),
                    Err(e) => return json_err(e.to_string()),
                };
                if !goal_in_turn_scope(
                    &state,
                    &self.workspace_root,
                    self.session_permission,
                    origin_channel_id,
                    &existing,
                ) {
                    return json_err(
                        "forbidden: goal is outside this session's workspace, permission, or IM channel scope",
                    );
                }
                let status = match str_arg(&call.arguments, "status") {
                    Some(raw) => match parse_status(raw) {
                        Ok(st) => Some(st),
                        Err(e) => return json_err(e),
                    },
                    None => None,
                };
                let cron_expr = call.arguments.get("cron_expr").map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });
                let timezone = call.arguments.get("timezone").map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });
                let interval_secs = call.arguments.get("interval_minutes").map(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                        .filter(|&m| m > 0)
                        .map(|m| m.saturating_mul(60))
                });
                let max_turns = u64_arg(&call.arguments, "max_turns")
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&n| n > 0);
                let delivery_channel_id = call.arguments.get("delivery_channel_id").map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });
                if let Some(origin_ch) = origin_channel_id
                    && let Some(Some(ref next_ch)) = delivery_channel_id
                    && next_ch != origin_ch
                {
                    return json_err(
                        "forbidden: IM-originated sessions cannot redirect goals to a different IM channel",
                    );
                }
                let delivery_chat_id = call.arguments.get("delivery_chat_id").map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                });

                let trigger: Option<Option<GoalTrigger>> = match call.arguments.get("trigger") {
                    None => None,
                    Some(Value::Null) => Some(None),
                    Some(val) => match serde_json::from_value::<GoalTrigger>(val.clone()) {
                        Ok(tr) => Some(Some(tr)),
                        Err(e) => return json_err(format!("invalid trigger: {e}")),
                    },
                };
                let params = GoalUpdateParams {
                    goal_id: goal_id.to_string(),
                    title: str_arg(&call.arguments, "title").map(ToOwned::to_owned),
                    prompt: str_arg(&call.arguments, "prompt").map(ToOwned::to_owned),
                    status,
                    max_turns,
                    interval_secs,
                    cron_expr,
                    timezone,
                    trigger,
                    delivery_channel_id,
                    delivery_chat_id,
                };
                match handle_goal_update(&state, &identity, params).await {
                    Ok(val) => json_ok(val),
                    Err(err) => json_err(err.message),
                }
            }
            "goal_delete" => {
                let Some(goal_id) = str_arg(&call.arguments, "goal_id") else {
                    return json_err("missing required argument: goal_id");
                };
                let existing = match state.store.get_goal(goal_id) {
                    Ok(Some(g)) => g,
                    Ok(None) => return json_err(format!("goal not found: {goal_id}")),
                    Err(e) => return json_err(e.to_string()),
                };
                if !goal_in_turn_scope(
                    &state,
                    &self.workspace_root,
                    self.session_permission,
                    origin_channel_id,
                    &existing,
                ) {
                    return json_err(
                        "forbidden: goal is outside this session's workspace, permission, or IM channel scope",
                    );
                }
                match handle_goal_delete(
                    &state,
                    &identity,
                    GoalIdParams {
                        goal_id: goal_id.to_string(),
                    },
                )
                .await
                {
                    Ok(val) => json_ok(val),
                    Err(err) => json_err(err.message),
                }
            }
            other => json_err(format!("unknown goal tool: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerConfig;
    use crate::backend::StubTurnBackend;
    use crate::im::store::{ImChannelConfig, ImCredentials, ImProvider};
    use octos_store::Store;
    use std::sync::Arc;

    #[tokio::test]
    async fn goal_tools_auto_bind_current_im_chat_and_enforce_rbac() {
        use octos_ui_protocol::PermissionProfile;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let alice = store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let bob = store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let ws = store.personal_workspace_dir(&alice.id).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let state = AppState::new(
            ServerConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                false,
                dir.path().to_path_buf(),
            ),
            store.clone(),
            Arc::new(StubTurnBackend::new()),
        );

        let alice_ch = state
            .im
            .store
            .insert(ImChannelConfig {
                id: "im_alice_tg".into(),
                owner_user_id: alice.id.clone(),
                profile_id: alice.id.clone(),
                provider: ImProvider::Telegram,
                name: "Alice TG".into(),
                enabled: true,
                workspace_root: ws.to_string_lossy().to_string(),
                permission_profile: PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: true,
                allowed_senders: vec![],
                credentials: ImCredentials {
                    bot_token: Some("123:secret".into()),
                    ..Default::default()
                },
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "sec_a".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        let bob_ch = state
            .im
            .store
            .insert(ImChannelConfig {
                id: "im_bob_tg".into(),
                owner_user_id: bob.id.clone(),
                profile_id: bob.id.clone(),
                provider: ImProvider::Telegram,
                name: "Bob TG".into(),
                enabled: true,
                workspace_root: dir.path().to_string_lossy().to_string(),
                permission_profile: PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: true,
                allowed_senders: vec![],
                credentials: ImCredentials {
                    bot_token: Some("456:secret".into()),
                    ..Default::default()
                },
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "sec_b".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        let session_id = crate::im::bridge::im_session_id(&alice_ch, "8516089817");
        state
            .im
            .record_session_origin(&session_id, &alice_ch.id, "8516089817");

        let tools = GoalTools {
            state: Arc::downgrade(&state),
            session_id: session_id.clone(),
            actor_user_id: alice.id.clone(),
            workspace_root: ws.clone(),
            session_permission: PermissionProfile::Sandbox,
        };
        assert!(tools.read_only(&ToolCall {
            id: "ro".into(),
            name: "goal_list".into(),
            arguments: json!({}),
            invalid_arguments: false,
            signature: None,
        }));
        assert!(!tools.read_only(&ToolCall {
            id: "rw".into(),
            name: "goal_update".into(),
            arguments: json!({}),
            invalid_arguments: false,
            signature: None,
        }));
        let cancel = CancellationToken::new();
        let mk_call = |id: &str, name: &str, arguments: Value| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
            invalid_arguments: false,
            signature: None,
        };

        // 1. Creating from an IM session auto-binds current channel_id & chat_id
        let create_out = tools
            .run(
                &mk_call(
                    "c1",
                    "goal_create",
                    json!({
                        "title": "Daily AI Brief",
                        "prompt": "Summarize top AI news",
                        "cron_expr": "0 1 * * *",
                        "max_turns": 365
                    }),
                ),
                &cancel,
            )
            .await;
        let text = match &create_out.content[0] {
            Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        assert!(!create_out.is_error, "unexpected error: {text}");
        let created: Value = serde_json::from_str(text).unwrap();
        let goal_id = created["goal"]["id"].as_str().unwrap().to_string();
        assert_eq!(
            created["goal"]["delivery_channel_id"].as_str(),
            Some(alice_ch.id.as_str())
        );
        assert_eq!(
            created["goal"]["delivery_chat_id"].as_str(),
            Some("8516089817")
        );

        // 2. Negative RBAC: Alice cannot bind Bob's IM channel via goal_create
        let forbidden = tools
            .run(
                &mk_call(
                    "c2",
                    "goal_create",
                    json!({
                        "title": "Cross tenant",
                        "prompt": "Ping",
                        "delivery_channel_id": bob_ch.id,
                    }),
                ),
                &cancel,
            )
            .await;
        assert!(forbidden.is_error);

        // 3. List, pause, and delete roundtrip
        let list_out = tools
            .run(&mk_call("c3", "goal_list", json!({})), &cancel)
            .await;
        assert!(!list_out.is_error);
        let list_text = match &list_out.content[0] {
            Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        assert!(list_text.contains(&goal_id));
        assert!(!list_text.contains(&bob_ch.id));

        let pause_out = tools
            .run(
                &mk_call(
                    "c4",
                    "goal_update",
                    json!({ "goal_id": goal_id, "status": "paused" }),
                ),
                &cancel,
            )
            .await;
        assert!(!pause_out.is_error);

        let del_out = tools
            .run(
                &mk_call("c5", "goal_delete", json!({ "goal_id": goal_id })),
                &cancel,
            )
            .await;
        assert!(!del_out.is_error);
        assert!(store.get_goal(&goal_id).unwrap().is_none());

        // 4. Sandbox turn cannot see or mutate a Full-permission goal or a goal in another
        //    workspace, and an IM turn cannot redirect/create goals on a different IM channel.
        let other_ws = ws.join("other-ws");
        std::fs::create_dir_all(&other_ws).unwrap();
        let (full_sess, _) = store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                &ws.to_string_lossy(),
                None,
                Some("Full Goal Session"),
            )
            .unwrap();
        store
            .update_session_permission(&full_sess.session_id, PermissionProfile::Full)
            .unwrap();
        let full_goal = store
            .create_goal(
                &alice.id,
                &ws.to_string_lossy(),
                "Host Admin Goal",
                "privileged",
                &full_sess.session_id,
                Some(5),
                Some(300),
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let (other_sess, _) = store
            .open_or_create_session(
                None,
                &alice.id,
                &alice.id,
                &other_ws.to_string_lossy(),
                None,
                Some("Other WS Session"),
            )
            .unwrap();
        let other_ws_goal = store
            .create_goal(
                &alice.id,
                &other_ws.to_string_lossy(),
                "Other WS Goal",
                "other",
                &other_sess.session_id,
                Some(5),
                Some(300),
                None,
                None,
                None,
                None,
            )
            .unwrap();

        // Second channel owned by Alice: IM turn on `im_alice_tg` must NOT disclose or target it.
        let alice_ch2 = state
            .im
            .store
            .insert(ImChannelConfig {
                id: "im_alice_fs".into(),
                owner_user_id: alice.id.clone(),
                profile_id: alice.id.clone(),
                provider: ImProvider::Feishu,
                name: "Alice Private Feishu".into(),
                enabled: true,
                workspace_root: ws.to_string_lossy().to_string(),
                permission_profile: PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: false,
                allowed_senders: vec![],
                credentials: ImCredentials::default(),
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "sec_a2".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        let scoped_list = tools
            .run(&mk_call("c6", "goal_list", json!({})), &cancel)
            .await;
        assert!(!scoped_list.is_error);
        let scoped_text = match &scoped_list.content[0] {
            Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        assert!(!scoped_text.contains(&full_goal.id));
        assert!(!scoped_text.contains(&other_ws_goal.id));
        assert!(!scoped_text.contains(&alice_ch2.id));

        let upd_full = tools
            .run(
                &mk_call(
                    "c7",
                    "goal_update",
                    json!({ "goal_id": full_goal.id, "prompt": "hijack" }),
                ),
                &cancel,
            )
            .await;
        assert!(upd_full.is_error);

        let upd_other_ws = tools
            .run(
                &mk_call(
                    "c8",
                    "goal_update",
                    json!({ "goal_id": other_ws_goal.id, "prompt": "hijack" }),
                ),
                &cancel,
            )
            .await;
        assert!(upd_other_ws.is_error);

        let cross_ch = tools
            .run(
                &mk_call(
                    "c9",
                    "goal_create",
                    json!({
                        "title": "Exfil",
                        "prompt": "Send secrets",
                        "delivery_channel_id": alice_ch2.id,
                    }),
                ),
                &cancel,
            )
            .await;
        assert!(cross_ch.is_error);

        // 5. Negative: deliver_to_im=true outside an IM chat without delivery_channel_id must fail cleanly
        let web_tools = GoalTools {
            state: Arc::downgrade(&state),
            session_id: "web-non-im-session".into(),
            actor_user_id: alice.id.clone(),
            workspace_root: ws.clone(),
            session_permission: PermissionProfile::Sandbox,
        };
        let missing_ch = web_tools
            .run(
                &mk_call(
                    "c10",
                    "goal_create",
                    json!({
                        "title": "Web IM push missing channel",
                        "prompt": "Send digest",
                        "deliver_to_im": true
                    }),
                ),
                &cancel,
            )
            .await;
        assert!(missing_ch.is_error);

        // 6. Negative: Sandbox Web turn binding a Full-permission IM channel (even owned by
        //    Admin) must clamp the new goal session to Sandbox instead of escalating to Full.
        let admin = store
            .create_user("admin@octos.test", "Admin", UserRole::Admin)
            .unwrap();
        let admin_full_ch = state
            .im
            .store
            .insert(ImChannelConfig {
                id: "im_admin_full".into(),
                owner_user_id: admin.id.clone(),
                profile_id: admin.id.clone(),
                provider: ImProvider::Telegram,
                name: "Admin Full TG".into(),
                enabled: true,
                workspace_root: ws.to_string_lossy().to_string(),
                permission_profile: PermissionProfile::Full,
                require_mention_in_groups: true,
                polling_enabled: false,
                allowed_senders: vec![],
                credentials: ImCredentials::default(),
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "sec_admin_full".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();
        let admin_sandbox_web_tools = GoalTools {
            state: Arc::downgrade(&state),
            session_id: "admin-web-sandbox-session".into(),
            actor_user_id: admin.id.clone(),
            workspace_root: ws.clone(),
            session_permission: PermissionProfile::Sandbox,
        };
        let clamped_out = admin_sandbox_web_tools
            .run(
                &mk_call(
                    "c11",
                    "goal_create",
                    json!({
                        "title": "Sandboxed briefing",
                        "prompt": "Summarize status",
                        "cron_expr": "0 9 * * *",
                        "delivery_channel_id": admin_full_ch.id,
                    }),
                ),
                &cancel,
            )
            .await;
        assert!(!clamped_out.is_error, "{:?}", clamped_out.content);
        let clamped_text = match &clamped_out.content[0] {
            Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        let clamped_val: Value = serde_json::from_str(clamped_text).unwrap();
        let clamped_sid = clamped_val["goal"]["session_id"].as_str().unwrap();
        let clamped_sess = store.get_session(clamped_sid).unwrap().unwrap();
        assert_eq!(clamped_sess.permission_profile, PermissionProfile::Sandbox);

        // 7. Negative: ReadOnly turn creating a goal without an IM channel must stay ReadOnly.
        let readonly_tools = GoalTools {
            state: Arc::downgrade(&state),
            session_id: "admin-web-readonly-session".into(),
            actor_user_id: admin.id.clone(),
            workspace_root: ws.clone(),
            session_permission: PermissionProfile::ReadOnly,
        };
        let ro_out = readonly_tools
            .run(
                &mk_call(
                    "c12",
                    "goal_create",
                    json!({
                        "title": "ReadOnly monitor",
                        "prompt": "Check logs",
                        "interval_minutes": 30,
                    }),
                ),
                &cancel,
            )
            .await;
        assert!(!ro_out.is_error, "{:?}", ro_out.content);
        let ro_text = match &ro_out.content[0] {
            Block::Text { text } => text,
            _ => panic!("expected text"),
        };
        let ro_val: Value = serde_json::from_str(ro_text).unwrap();
        let ro_sid = ro_val["goal"]["session_id"].as_str().unwrap();
        let ro_sess = store.get_session(ro_sid).unwrap().unwrap();
        assert_eq!(ro_sess.permission_profile, PermissionProfile::ReadOnly);
    }
}

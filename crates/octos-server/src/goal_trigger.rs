//! Event-driven proactive triggers for Goals:
//! - Zero-LLM preflight MCP pollers (`McpPoll`, `CalendarUpcoming`) with bounded external-ID cursors
//! - Push-driven IM watchers (`ImEvent`: `@` mention and/or keyword match on Feishu/Telegram/WeChat)
//! - Signed public webhook endpoint (`POST /api/goals/webhook/{goal_id}/{secret}`) with GitHub HMAC
//! - `GOAL_NO_NOTIFY` sentinel to let LLM-verified watchers stay silent on false positives

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use chrono::{DateTime, Duration, Utc};
use eyre::{Result, bail};
use octos_harness::{McpConfig, McpManager};
use octos_ui_protocol::{GoalRecord, GoalStatus, GoalTrigger, McpTransport};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::im::bridge::InboundImMessage;
use crate::im::crypto::{ct_eq, hex_lower, hmac_sha256};
use crate::im::store::ImChannelConfig;

const MAX_CURSOR_IDS: usize = 200;
const MAX_TRIGGER_EVENT_CHARS: usize = 4_000;
const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;

pub(crate) enum TriggerEval {
    Idle {
        next_cursor: Option<String>,
    },
    Fired {
        event_context: String,
        next_cursor: Option<String>,
    },
}

/// True when the assistant's reply contains a standalone `GOAL_NO_NOTIFY` directive,
/// suppressing proactive IM delivery for false-positive watcher events.
pub fn response_skips_delivery(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.eq_ignore_ascii_case("GOAL_NO_NOTIFY")
            || trimmed.eq_ignore_ascii_case("<GOAL_NO_NOTIFY/>")
            || trimmed
                .get(.."GOAL_NO_NOTIFY:".len())
                .is_some_and(|p| p.eq_ignore_ascii_case("GOAL_NO_NOTIFY:"))
    })
}

pub fn strip_goal_no_notify_lines(text: &str) -> String {
    text.lines()
        .filter(|line| !response_skips_delivery(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn sha256_hex(secret: &str) -> String {
    let digest = Sha256::digest(secret.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// If `trigger` is a `Webhook` without `secret_hash`, generate a fresh random URL-safe
/// secret, store its SHA-256 hash on the trigger, and return the plaintext secret once.
pub fn prepare_webhook_trigger(
    trigger: Option<GoalTrigger>,
) -> (Option<GoalTrigger>, Option<String>) {
    match trigger {
        Some(GoalTrigger::Webhook {
            secret_hash: None,
            provider,
            event_filter,
        }) => {
            let secret = octos_store::generate_token();
            let hash = sha256_hex(&secret);
            (
                Some(GoalTrigger::Webhook {
                    secret_hash: Some(hash),
                    provider,
                    event_filter,
                }),
                Some(secret),
            )
        }
        other => (other, None),
    }
}

fn load_cursor_ids(raw: Option<&str>) -> VecDeque<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .map(VecDeque::from)
        .unwrap_or_default()
}

fn save_cursor_ids(ids: &VecDeque<String>) -> Option<String> {
    let vec: Vec<&String> = ids.iter().collect();
    serde_json::to_string(&vec).ok()
}

fn push_bounded_id(ids: &mut VecDeque<String>, id: String) {
    if ids.iter().any(|existing| existing == &id) {
        return;
    }
    ids.push_back(id);
    while ids.len() > MAX_CURSOR_IDS {
        ids.pop_front();
    }
}

async fn connect_single_mcp(
    state: &AppState,
    profile_id: &str,
    connector_id_or_name: &str,
    workspace_root: &str,
) -> Result<(String, McpManager)> {
    let all = state.store.list_mcp_connectors(profile_id)?;
    let target = all
        .into_iter()
        .find(|c| c.enabled && (c.id == connector_id_or_name || c.name == connector_id_or_name))
        .ok_or_else(|| eyre::eyre!("enabled MCP connector not found: `{connector_id_or_name}`"))?;
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let resolved = state
        .mcp_oauth
        .resolve_connector_with_oauth(&state.store, target, allow_private)
        .await;
    let name = resolved.name.clone();
    let cfg = match &resolved.transport {
        McpTransport::Stdio { command, args, env } => McpConfig::Stdio {
            command: command.clone(),
            args: args.clone(),
            env: env.clone(),
            cwd: Some(Path::new(workspace_root).to_path_buf()),
        },
        McpTransport::Http { url, headers } => McpConfig::Http {
            url: url.clone(),
            bearer_token_env: None,
            headers: headers.clone(),
        },
    };
    let mut mgr = McpManager::default();
    mgr.connect_with_policy(&name, cfg, allow_private).await?;
    Ok((name, mgr))
}

fn resolve_local_tool_name(mgr: &McpManager, requested: &str) -> Result<String> {
    let specs = mgr.specs();
    if let Some(exact) = specs.iter().find(|s| s.name == requested) {
        return Ok(exact.name.clone());
    }
    let suffix = format!("__{requested}");
    if let Some(matched) = specs.iter().find(|s| s.name.ends_with(&suffix)) {
        return Ok(matched.name.clone());
    }
    let needle = requested.to_ascii_lowercase();
    if let Some(matched) = specs.iter().find(|s| {
        s.name
            .to_ascii_lowercase()
            .ends_with(&format!("__{needle}"))
    }) {
        return Ok(matched.name.clone());
    }
    bail!("MCP tool `{requested}` not found on connector")
}

fn extract_items(payload: &Value, item_path: Option<&str>) -> Vec<Value> {
    if let Some(path) = item_path.map(str::trim).filter(|s| !s.is_empty()) {
        let pointer = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{}", path.replace('.', "/"))
        };
        if let Some(arr) = payload.pointer(&pointer).and_then(Value::as_array) {
            return arr.clone();
        }
    }
    if let Some(arr) = payload.as_array() {
        return arr.clone();
    }
    if let Some(obj) = payload.as_object() {
        for key in [
            "items",
            "messages",
            "events",
            "workflow_runs",
            "pull_requests",
            "pulls",
            "issues",
            "threads",
            "results",
            "data",
        ] {
            if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                return arr.clone();
            }
        }
    }
    Vec::new()
}

fn extract_item_id(item: &Value, id_field: Option<&str>) -> Option<String> {
    if let Some(field) = id_field.map(str::trim).filter(|s| !s.is_empty())
        && let Some(val) = item.get(field)
    {
        return value_as_id(val);
    }
    for key in [
        "id",
        "eventId",
        "messageId",
        "threadId",
        "message_id",
        "thread_id",
        "event_id",
        "run_id",
        "number",
        "pull_number",
        "html_url",
        "url",
    ] {
        if let Some(val) = item.get(key)
            && let Some(id) = value_as_id(val)
        {
            return Some(id);
        }
    }
    None
}

fn value_as_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_event_start_utc(item: &Value) -> Option<DateTime<Utc>> {
    let raw = item
        .pointer("/start/dateTime")
        .or_else(|| item.pointer("/start/date_time"))
        .or_else(|| item.get("startTime"))
        .or_else(|| item.get("start_time"))
        .or_else(|| item.get("start"))
        .and_then(Value::as_str)?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
        .ok()
        .map(|ndt| ndt.and_utc())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("\n...[truncated]");
    out
}

/// Zero-LLM preflight evaluation for poll-based proactive triggers (`McpPoll` and
/// `CalendarUpcoming`). Returns `TriggerEval::Idle` when nothing new matched so
/// zero LLM tokens are spent.
pub(crate) async fn evaluate_poll_trigger(
    state: &AppState,
    goal: &GoalRecord,
) -> Result<TriggerEval> {
    let existing_cursor_raw = state.store.get_goal_trigger_cursor(&goal.id)?;
    let is_first_poll = existing_cursor_raw.is_none();
    let mut seen_ids = load_cursor_ids(existing_cursor_raw.as_deref());

    match &goal.trigger {
        Some(GoalTrigger::McpPoll {
            connector_id,
            tool_name,
            arguments,
            item_path,
            id_field,
            match_contains,
        }) => {
            let (conn_name, mgr) =
                connect_single_mcp(state, &goal.profile_id, connector_id, &goal.workspace_root)
                    .await?;
            let local_tool = resolve_local_tool_name(&mgr, tool_name)?;
            let args = if arguments.is_object() {
                arguments.clone()
            } else {
                json!({})
            };
            let payload = mgr.call_json(&local_tool, args).await?;
            let items = extract_items(&payload, item_path.as_deref());
            let needle = match_contains
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);

            let mut matched_items: Vec<(String, Value)> = Vec::new();
            for item in items {
                let Some(id) = extract_item_id(&item, id_field.as_deref()) else {
                    continue;
                };
                if seen_ids.iter().any(|s| s == &id) {
                    continue;
                }
                if let Some(ref sub) = needle
                    && !item.to_string().to_ascii_lowercase().contains(sub)
                {
                    continue;
                }
                matched_items.push((id, item));
            }

            // Seed existing historical backlog silently on the very first poll if many
            // items already exist, avoiding a 50-item spam burst when creating a watcher.
            if is_first_poll && matched_items.len() > 3 {
                for (id, _) in matched_items {
                    push_bounded_id(&mut seen_ids, id);
                }
                return Ok(TriggerEval::Idle {
                    next_cursor: save_cursor_ids(&seen_ids),
                });
            }

            if matched_items.is_empty() {
                return Ok(TriggerEval::Idle {
                    next_cursor: existing_cursor_raw,
                });
            }

            let mut new_vals = Vec::new();
            for (id, val) in matched_items {
                push_bounded_id(&mut seen_ids, id);
                new_vals.push(val);
            }
            let summary_json = serde_json::to_string_pretty(&new_vals).unwrap_or_default();
            let ctx = format!(
                "Source: MCP watcher `{conn_name}` / `{tool_name}` ({} new item(s))\n{}",
                new_vals.len(),
                truncate_chars(&summary_json, MAX_TRIGGER_EVENT_CHARS)
            );
            Ok(TriggerEval::Fired {
                event_context: ctx,
                next_cursor: save_cursor_ids(&seen_ids),
            })
        }
        Some(GoalTrigger::CalendarUpcoming {
            connector_id,
            tool_name,
            lead_mins,
            calendar_id,
        }) => {
            let (conn_name, mgr) =
                connect_single_mcp(state, &goal.profile_id, connector_id, &goal.workspace_root)
                    .await?;
            let local_tool =
                if let Some(req) = tool_name.as_deref().filter(|s| !s.trim().is_empty()) {
                    resolve_local_tool_name(&mgr, req)?
                } else {
                    mgr.specs()
                        .into_iter()
                        .find(|s| {
                            let lc = s.name.to_ascii_lowercase();
                            lc.contains("list_events")
                                || lc.contains("list-events")
                                || lc.ends_with("__events")
                        })
                        .map(|s| s.name)
                        .ok_or_else(|| eyre::eyre!("no list_events tool found on `{conn_name}`"))?
                };
            let now = Utc::now();
            let lead = i64::from((*lead_mins).clamp(1, 24 * 60));
            let window_start = now - Duration::minutes(2);
            let window_end = now + Duration::minutes(lead);
            let tool_spec = mgr.specs().into_iter().find(|s| s.name == local_tool);
            let args = if tool_spec
                .as_ref()
                .is_some_and(|s| s.parameters.pointer("/properties/startTime").is_some())
            {
                // Official Google Calendar MCP (`startTime` / `endTime` + `timeZone`, no `singleEvents`).
                let mut obj = serde_json::Map::new();
                if let Some(cal) = calendar_id.as_deref().filter(|s| !s.trim().is_empty()) {
                    obj.insert("calendarId".into(), json!(cal));
                }
                obj.insert(
                    "startTime".into(),
                    json!(window_start.format("%Y-%m-%dT%H:%M:%S").to_string()),
                );
                obj.insert(
                    "endTime".into(),
                    json!(window_end.format("%Y-%m-%dT%H:%M:%S").to_string()),
                );
                obj.insert("timeZone".into(), json!("UTC"));
                obj.insert("orderBy".into(), json!("startTime"));
                obj.insert("pageSize".into(), json!(20));
                Value::Object(obj)
            } else if tool_spec
                .as_ref()
                .is_some_and(|s| s.parameters.pointer("/properties/time_min").is_some())
            {
                json!({
                    "calendar_id": calendar_id.as_deref().unwrap_or("primary"),
                    "time_min": window_start.to_rfc3339(),
                    "time_max": window_end.to_rfc3339(),
                    "single_events": true,
                })
            } else {
                json!({
                    "calendarId": calendar_id.as_deref().unwrap_or("primary"),
                    "timeMin": window_start.to_rfc3339(),
                    "timeMax": window_end.to_rfc3339(),
                    "singleEvents": true,
                    "orderBy": "startTime",
                })
            };
            let payload = mgr.call_json(&local_tool, args).await?;
            let items = extract_items(&payload, None);
            let mut upcoming = Vec::new();
            for item in items {
                let Some(id) = extract_item_id(&item, None) else {
                    continue;
                };
                if seen_ids.iter().any(|s| s == &id) {
                    continue;
                }
                if let Some(start_dt) = parse_event_start_utc(&item)
                    && (start_dt < window_start || start_dt > window_end)
                {
                    continue;
                }
                push_bounded_id(&mut seen_ids, id);
                upcoming.push(item);
            }
            if upcoming.is_empty() {
                return Ok(TriggerEval::Idle {
                    next_cursor: existing_cursor_raw,
                });
            }
            let summary_json = serde_json::to_string_pretty(&upcoming).unwrap_or_default();
            let ctx = format!(
                "Source: Upcoming calendar event(s) within {lead} minutes from `{conn_name}` ({} event(s))\n{}",
                upcoming.len(),
                truncate_chars(&summary_json, MAX_TRIGGER_EVENT_CHARS)
            );
            Ok(TriggerEval::Fired {
                event_context: ctx,
                next_cursor: save_cursor_ids(&seen_ids),
            })
        }
        _ => Ok(TriggerEval::Idle {
            next_cursor: existing_cursor_raw,
        }),
    }
}

/// Evaluate active `ImEvent` goals when an inbound Feishu / Telegram / WeChat message arrives.
/// Runs before group `@` gating so passive group keyword/mention watchers work without forcing
/// the bot to reply to every group message.
pub fn dispatch_im_event_triggers(
    state: &Arc<AppState>,
    cfg: &ImChannelConfig,
    msg: &InboundImMessage,
) {
    let Ok(goals) = state.store.list_active_im_event_goals(&cfg.id) else {
        return;
    };
    if goals.is_empty() {
        return;
    }
    let text_lc = msg.text.to_ascii_lowercase();
    for goal in goals {
        let Some(GoalTrigger::ImEvent {
            chat_id,
            on_mention,
            keywords,
            ..
        }) = &goal.trigger
        else {
            continue;
        };
        if let Some(expected_chat) = chat_id.as_deref().filter(|s| !s.trim().is_empty())
            && expected_chat != msg.chat_id
        {
            continue;
        }
        let mention_hit = *on_mention && msg.mentioned_bot;
        let keyword_hit = !keywords.is_empty()
            && keywords.iter().any(|kw| {
                let k = kw.trim().to_ascii_lowercase();
                !k.is_empty() && text_lc.contains(&k)
            });
        // Match when (on_mention && mentioned_bot) OR keyword matches (or any message if neither constrained).
        let matched = if !*on_mention && keywords.is_empty() {
            true
        } else {
            mention_hit || keyword_hit
        };
        if !matched {
            continue;
        }
        // Owner / admin isolation: only trigger goals owned by this channel's owner (or admin in solo mode).
        if !state.config.solo_mode && goal.profile_id != cfg.owner_user_id {
            continue;
        }
        let sender = msg
            .sender_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&msg.sender_id);
        let chat_label = msg
            .chat_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&msg.chat_id);
        let ctx = format!(
            "Source: IM event on `{}` ({}) · chat `{}` · sender `{}` · mentioned_bot={}\nMessage:\n{}",
            cfg.name,
            cfg.provider.as_str(),
            chat_label,
            sender,
            msg.mentioned_bot,
            truncate_chars(&msg.text, MAX_TRIGGER_EVENT_CHARS),
        );
        state
            .goals
            .spawn_run_now_with_event(state.clone(), goal.id.clone(), ctx);
    }
}

/// Extract a short string field value (`"key": "value"`) from a UTF-8 JSON payload
/// without constructing an unbounded dynamic DOM tree from untrusted webhook bytes.
fn extract_json_string_field(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut offset = 0usize;
    while let Some(rel) = raw[offset..].find(&needle) {
        let after_key = offset + rel + needle.len();
        let rest = raw[after_key..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let val_rest = after_colon.trim_start();
            if let Some(inner) = val_rest.strip_prefix('"') {
                let mut out = String::new();
                let mut escaped = false;
                for ch in inner.chars().take(128) {
                    if escaped {
                        out.push(ch);
                        escaped = false;
                        continue;
                    }
                    match ch {
                        '\\' => escaped = true,
                        '"' => {
                            let trimmed = out.trim();
                            return (!trimmed.is_empty()).then(|| trimmed.to_string());
                        }
                        other => out.push(other),
                    }
                }
            }
        }
        offset = after_key;
    }
    None
}

/// Public signed Goal webhook endpoint: `POST /api/goals/webhook/{goal_id}/{secret}`.
/// Supports both direct path-secret authentication and GitHub `X-Hub-Signature-256` HMAC.
pub async fn handle_goal_webhook(
    State(state): State<Arc<AppState>>,
    AxumPath((goal_id, secret)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "webhook payload too large" })),
        );
    }
    let Ok(Some(goal)) = state.store.get_goal(&goal_id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "goal not found" })),
        );
    };
    if goal.status != GoalStatus::Active {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": format!("goal is {}", goal.status.as_str()) })),
        );
    }
    let Some(GoalTrigger::Webhook {
        secret_hash: Some(expected_hash),
        provider,
        event_filter,
    }) = &goal.trigger
    else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "goal does not have a webhook trigger configured" })),
        );
    };

    let provided_hash = sha256_hex(&secret);
    if !ct_eq(&provided_hash, expected_hash) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid webhook secret" })),
        );
    }

    // If caller supplied a GitHub HMAC-SHA256 header, verify it against the path secret too.
    if let Some(sig_hdr) = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
    {
        let expected_sig = format!(
            "sha256={}",
            hex_lower(&hmac_sha256(secret.as_bytes(), &body))
        );
        if !ct_eq(sig_hdr, &expected_sig) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid X-Hub-Signature-256 signature" })),
            );
        }
    }

    let event_name = headers
        .get("x-github-event")
        .or_else(|| headers.get("x-event-type"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let body_text = String::from_utf8_lossy(&body);
    let mut body_actions: Vec<String> = Vec::new();
    for key in ["action", "conclusion", "event"] {
        if let Some(val) = extract_json_string_field(&body_text, key)
            && !body_actions.iter().any(|a| a.eq_ignore_ascii_case(&val))
        {
            body_actions.push(val);
        }
    }
    let primary_action = body_actions.first().cloned();

    if !event_filter.is_empty() {
        let matched = event_filter.iter().any(|flt| {
            let f = flt.trim().to_ascii_lowercase();
            if f.is_empty() {
                return false;
            }
            let ev_ok = event_name
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(&f));
            let act_ok = body_actions.iter().any(|a| {
                a.eq_ignore_ascii_case(&f)
                    || event_name
                        .as_deref()
                        .is_some_and(|e| format!("{e}.{a}").eq_ignore_ascii_case(&f))
            });
            ev_ok || act_ok
        });
        if !matched {
            return (
                StatusCode::ACCEPTED,
                Json(json!({ "accepted": false, "reason": "event filtered out" })),
            );
        }
    }

    let ctx = format!(
        "Source: Webhook trigger (provider={}, event={}, action={})\nPayload:\n{}",
        provider.as_deref().unwrap_or("generic"),
        event_name.as_deref().unwrap_or("unknown"),
        primary_action.as_deref().unwrap_or("-"),
        truncate_chars(body_text.trim(), MAX_TRIGGER_EVENT_CHARS),
    );
    let spawned = state
        .goals
        .spawn_run_now_with_event(state.clone(), goal.id.clone(), ctx);
    (
        StatusCode::ACCEPTED,
        Json(json!({ "accepted": true, "spawned": spawned, "goal_id": goal.id })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_no_notify_detection_and_stripping_works() {
        let reply = "Nothing urgent found.\nGOAL_NO_NOTIFY\n";
        assert!(response_skips_delivery(reply));
        assert_eq!(strip_goal_no_notify_lines(reply), "Nothing urgent found.");
        assert!(!response_skips_delivery("Important invoice received!"));
    }

    #[test]
    fn prepare_webhook_trigger_generates_secret_and_hash_once() {
        let (tr, secret) = prepare_webhook_trigger(Some(GoalTrigger::Webhook {
            secret_hash: None,
            provider: Some("github".into()),
            event_filter: vec!["workflow_run.failure".into()],
        }));
        let secret = secret.expect("generated plaintext secret");
        assert!(secret.len() >= 32);
        match tr {
            Some(GoalTrigger::Webhook {
                secret_hash: Some(h),
                provider,
                event_filter,
            }) => {
                assert_eq!(h, sha256_hex(&secret));
                assert_eq!(provider.as_deref(), Some("github"));
                assert_eq!(event_filter, vec!["workflow_run.failure"]);
            }
            other => panic!("unexpected trigger: {other:?}"),
        }
    }

    #[test]
    fn cursor_ids_are_deduped_and_bounded() {
        let mut q = load_cursor_ids(None);
        for i in 0..250 {
            push_bounded_id(&mut q, format!("id_{i}"));
        }
        assert_eq!(q.len(), MAX_CURSOR_IDS);
        assert_eq!(q.front().map(String::as_str), Some("id_50"));
        let raw = save_cursor_ids(&q);
        let reloaded = load_cursor_ids(raw.as_deref());
        assert_eq!(reloaded.len(), MAX_CURSOR_IDS);
    }

    #[test]
    fn extract_items_and_ids_handles_gmail_calendar_and_github_shapes() {
        let gmail = json!({ "messages": [{ "id": "m1", "snippet": "invoice" }] });
        let items = extract_items(&gmail, None);
        assert_eq!(items.len(), 1);
        assert_eq!(extract_item_id(&items[0], None).as_deref(), Some("m1"));

        let gh = json!({ "workflow_runs": [{ "id": 99123, "conclusion": "failure" }] });
        let items = extract_items(&gh, None);
        assert_eq!(items.len(), 1);
        assert_eq!(extract_item_id(&items[0], None).as_deref(), Some("99123"));
    }
}

//! Unified approval coordinator across Web UI, Telegram inline buttons, Feishu interactive
//! cards, and cross-platform IM text-reply fallback.
//!
//! Plain async functions (no wrapper layers):
//! - `dispatch_im_approval`: persists row in SQLite, pushes to `SessionHub`, and sends an
//!   interactive approval card to Telegram / Feishu (or plain prompt on WeChat/Slack/WeCom).
//! - `resolve_approval`: atomically claims the pending decision, wakes live in-flight turns
//!   (fast path) OR resumes paused `WaitingApproval` Goals (slow path), syncs `SessionHub`,
//!   and updates any sent Telegram / Feishu cards to remove buttons.

use std::sync::Arc;

use octos_store::PendingApprovalRow;
use octos_ui_protocol::{ApprovalDecision, GoalStatus, PendingApproval, events};
use serde_json::{Value, json};
use tracing::warn;

use crate::AppState;
use crate::im::store::{ImChannelConfig, ImProvider};

pub const DEFAULT_IM_APPROVAL_TTL_SECS: i64 = 10 * 60;
pub const DEFAULT_GOAL_APPROVAL_TTL_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone)]
pub enum ResolveApprovalOutcome {
    Resolved {
        decision: ApprovalDecision,
        resumed_goal: bool,
        row: Box<PendingApprovalRow>,
    },
    AlreadyResolved,
    NotFound,
}

fn decision_str(d: ApprovalDecision) -> &'static str {
    match d {
        ApprovalDecision::AllowOnce => "allow_once",
        ApprovalDecision::AllowSession => "allow_session",
        ApprovalDecision::Deny => "deny",
    }
}

fn status_for_decision(d: ApprovalDecision) -> &'static str {
    match d {
        ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => "approved",
        ApprovalDecision::Deny => "denied",
    }
}

pub fn format_approval_preview(approval: &PendingApproval) -> String {
    let raw = if let Some(cmd) = approval
        .input
        .get("cmd")
        .or_else(|| approval.input.get("command"))
        .and_then(Value::as_str)
    {
        cmd.to_string()
    } else if let Some(path) = approval.input.get("path").and_then(Value::as_str) {
        path.to_string()
    } else {
        serde_json::to_string(&approval.input).unwrap_or_default()
    };
    let trimmed = raw.trim();
    if trimmed.chars().count() <= 260 {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(260).collect();
        s.push('…');
        s
    }
}

/// Parse short Chinese / English text-reply approval responses for deadlock-free fallback
/// across Telegram, Feishu, WeChat, Slack, and WeCom.
pub fn parse_approval_text_reply(raw: &str) -> Option<ApprovalDecision> {
    let cleaned = raw
        .trim()
        .trim_end_matches(['!', '！', '.', '。', ',', '，'])
        .trim()
        .to_ascii_lowercase();
    match cleaned.as_str() {
        "批准" | "同意" | "允许" | "允许一次" | "确认" | "执行" | "ok" | "approve" | "allow"
        | "allow once" | "yes" | "y" => Some(ApprovalDecision::AllowOnce),
        "本会话允许" | "总是允许" | "始终允许" | "以后都允许" | "allow session" | "always"
        | "always allow" => Some(ApprovalDecision::AllowSession),
        "拒绝" | "不同意" | "取消" | "不执行" | "驳回" | "deny" | "reject" | "cancel" | "no"
        | "n" => Some(ApprovalDecision::Deny),
        _ => None,
    }
}

/// Persist a pending approval, broadcast it to Web clients via `SessionHub`, and send an
/// interactive approval card to the target IM channel/chat (if provided).
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_im_approval(
    state: &Arc<AppState>,
    approval: &PendingApproval,
    goal_id: Option<&str>,
    goal_title: Option<&str>,
    owner_user_id: &str,
    im_target: Option<(&str, &str)>,
    ttl_secs: i64,
) {
    let im_channel_id = im_target.map(|(cid, _)| cid);
    let im_chat_id = im_target.map(|(_, chat)| chat);
    if let Err(err) = state.store.insert_pending_approval(
        approval,
        goal_id,
        owner_user_id,
        im_channel_id,
        im_chat_id,
        ttl_secs,
    ) {
        warn!(request_id = %approval.request_id, error = %err, "failed to persist pending approval");
    }

    state.hub.push_pending_approval(approval.clone()).await;
    state.hub.emit_session_event(
        &approval.session_id,
        Some(&approval.turn_id),
        events::APPROVAL_REQUESTED,
        serde_json::to_value(approval).unwrap_or_default(),
    );

    let Some((channel_id, chat_id)) = im_target else {
        return;
    };
    let Some(cfg) = state.im.store.get(channel_id) else {
        return;
    };
    if !cfg.enabled {
        return;
    }

    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let sent_mid: Option<String> = match cfg.provider {
        ImProvider::Telegram => {
            match crate::im::telegram::send_telegram_approval_card(
                &cfg,
                chat_id,
                approval,
                goal_title,
                allow_private,
            )
            .await
            {
                Ok(mid) => mid.map(|m| m.to_string()),
                Err(err) => {
                    warn!(channel_id, request_id = %approval.request_id, error = %err, "Telegram approval card failed");
                    None
                }
            }
        }
        ImProvider::Feishu => {
            match crate::im::feishu::send_feishu_approval_card(
                &cfg,
                chat_id,
                approval,
                goal_title,
                allow_private,
            )
            .await
            {
                Ok(mid) => mid,
                Err(err) => {
                    warn!(channel_id, request_id = %approval.request_id, error = %err, "Feishu approval card failed");
                    None
                }
            }
        }
        ImProvider::Wechat | ImProvider::Slack | ImProvider::Wecom => {
            let header = goal_title
                .map(|t| format!("🔐 后台任务「{t}」请求操作审批"))
                .unwrap_or_else(|| "🔐 Octos 请求操作审批".into());
            let preview = format_approval_preview(approval);
            let body = format!(
                "{header}\n工具：`{}`\n说明：{}\n参数：{}\n\n请直接回复「批准」「本会话允许」或「拒绝」。",
                approval.tool_name, approval.summary, preview
            );
            if let Err(err) = crate::im::bridge::deliver_proactive_message(
                state,
                channel_id,
                Some(chat_id),
                &body,
                &[],
            )
            .await
            {
                warn!(channel_id, request_id = %approval.request_id, error = %err, "IM text approval prompt failed");
            }
            None
        }
    };

    if let Some(mid) = sent_mid {
        let _ = state
            .store
            .set_pending_approval_im_message(&approval.request_id, &mid);
    }
}

/// Canonical approval resolution across Web UI, Telegram buttons, Feishu cards, and IM text replies.
pub async fn resolve_approval(
    state: &Arc<AppState>,
    session_id: &str,
    request_id: &str,
    decision: ApprovalDecision,
    scope: Option<&str>,
    decided_by: &str,
    update_im_card: bool,
) -> ResolveApprovalOutcome {
    let existing = match state.store.get_pending_approval(request_id) {
        Ok(Some(row)) => row,
        Ok(None) => return ResolveApprovalOutcome::NotFound,
        Err(_) => return ResolveApprovalOutcome::NotFound,
    };
    if existing.session_id != session_id {
        return ResolveApprovalOutcome::NotFound;
    }
    if existing.status != "pending" {
        return ResolveApprovalOutcome::AlreadyResolved;
    }

    let effective_scope: Option<String> = if decision == ApprovalDecision::AllowSession {
        scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.suggested_scope.clone())
            .or_else(|| Some(existing.tool_name.clone()))
    } else {
        scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };

    let Ok(Some(claimed)) = state.store.claim_pending_approval_decision(
        request_id,
        session_id,
        status_for_decision(decision),
        decision_str(decision),
        effective_scope.as_deref(),
        decided_by,
    ) else {
        return ResolveApprovalOutcome::AlreadyResolved;
    };

    if decision == ApprovalDecision::AllowSession
        && let Some(sc) = effective_scope.as_deref()
    {
        let _ = state.store.add_approval_scope(session_id, sc);
    }

    // Fast path: wake an in-flight parked turn immediately.
    let live_res = state
        .backend
        .respond_approval_with_scope(session_id, request_id, decision, effective_scope.as_deref())
        .await;

    state
        .hub
        .resolve_pending_approval(session_id, request_id)
        .await;
    state.hub.emit_session_event(
        session_id,
        Some(&claimed.turn_id),
        events::APPROVAL_DECIDED,
        json!({
            "request_id": request_id,
            "decision": decision,
            "decided_by": decided_by,
        }),
    );

    // Slow path: live turn already yielded (e.g. timed out live wait or server restarted)
    // on a WaitingApproval Goal — grant the approved scope and resume the Goal cleanly.
    let mut resumed_goal = false;
    if let Some(goal_id) = claimed.goal_id.as_deref() {
        if live_res.is_ok() {
            // Live turn is resuming right now; flip status back to Active.
            if let Ok(Some(updated)) = state.store.set_goal_status(goal_id, GoalStatus::Active) {
                crate::goal::emit_goal_updated(state, &updated);
            }
        } else {
            match decision {
                ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession => {
                    let grant_scope = effective_scope
                        .as_deref()
                        .or(claimed.suggested_scope.as_deref())
                        .unwrap_or(&claimed.tool_name);
                    let _ = state.store.add_approval_scope(session_id, grant_scope);
                    if let Ok(Some(updated)) =
                        state.store.set_goal_status(goal_id, GoalStatus::Active)
                    {
                        crate::goal::emit_goal_updated(state, &updated);
                    }
                    resumed_goal = state
                        .goals
                        .spawn_run_now(state.clone(), goal_id.to_string());
                }
                ApprovalDecision::Deny => {
                    if let Ok(Some(goal)) = state.store.get_goal(goal_id) {
                        let next_status = if goal.cron_expr.is_some()
                            || goal.interval_secs.is_some()
                            || goal.trigger.as_ref().is_some_and(|t| t.is_recurring())
                        {
                            GoalStatus::Active
                        } else {
                            GoalStatus::Paused
                        };
                        if let Ok(Some(updated)) = state.store.set_goal_status(goal_id, next_status)
                        {
                            crate::goal::emit_goal_updated(state, &updated);
                        }
                    }
                }
            }
        }
    }

    if update_im_card {
        let st = state.clone();
        let row_clone = claimed.clone();
        tokio::spawn(async move {
            update_dispatched_im_card(&st, &row_clone, decision).await;
        });
    }

    ResolveApprovalOutcome::Resolved {
        decision,
        resumed_goal,
        row: Box::new(claimed),
    }
}

pub async fn update_dispatched_im_card(
    state: &Arc<AppState>,
    row: &PendingApprovalRow,
    decision: ApprovalDecision,
) {
    let (Some(channel_id), Some(chat_id), Some(message_id)) = (
        row.im_channel_id.as_deref(),
        row.im_chat_id.as_deref(),
        row.im_message_id.as_deref(),
    ) else {
        return;
    };
    let Some(cfg) = state.im.store.get(channel_id) else {
        return;
    };
    let approval = row.to_wire();
    let goal_title = row
        .goal_id
        .as_deref()
        .and_then(|gid| state.store.get_goal(gid).ok().flatten())
        .map(|g| g.title);
    let badge = decision_badge_label(decision);
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    match cfg.provider {
        ImProvider::Telegram => {
            if let Ok(mid) = message_id.parse::<i64>() {
                let _ = crate::im::telegram::edit_telegram_approval_message(
                    &cfg,
                    chat_id,
                    mid,
                    &approval,
                    goal_title.as_deref(),
                    badge,
                    allow_private,
                )
                .await;
            }
        }
        ImProvider::Feishu => {
            let card = crate::im::feishu::build_feishu_approval_card(
                &approval,
                goal_title.as_deref(),
                Some(badge),
            );
            let _ =
                crate::im::feishu::patch_feishu_card(&cfg, message_id, &card, allow_private).await;
        }
        _ => {}
    }
}

pub fn decision_badge_label(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::AllowOnce => "✅ 已批准（允许一次）",
        ApprovalDecision::AllowSession => "✅ 已批准（本会话允许）",
        ApprovalDecision::Deny => "❌ 已拒绝",
    }
}

pub fn sender_authorized_for_channel(
    cfg: &ImChannelConfig,
    sender_id: &str,
    chat_id: &str,
) -> bool {
    if !cfg.enabled {
        return false;
    }
    if cfg.allowed_senders.is_empty() {
        return true;
    }
    cfg.allowed_senders
        .iter()
        .any(|s| s == sender_id || s == chat_id)
}

/// Handle a Telegram inline keyboard callback (`ap:1:<id>`, `ap:s:<id>`, `ap:0:<id>`).
pub async fn handle_telegram_callback(
    state: &Arc<AppState>,
    channel_id: &str,
    cb: crate::im::telegram::TelegramCallbackAction,
) {
    let Some(cfg) = state.im.store.get(channel_id) else {
        return;
    };
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    if !sender_authorized_for_channel(&cfg, &cb.sender_id, &cb.chat_id) {
        let _ = crate::im::telegram::answer_telegram_callback_query(
            &cfg,
            &cb.callback_query_id,
            "无权审批该请求",
            allow_private,
        )
        .await;
        return;
    }
    let Some((decision, request_id)) = parse_telegram_callback_data(&cb.data) else {
        let _ = crate::im::telegram::answer_telegram_callback_query(
            &cfg,
            &cb.callback_query_id,
            "无效审批操作",
            allow_private,
        )
        .await;
        return;
    };
    let Ok(Some(row)) = state.store.get_pending_approval(request_id) else {
        let _ = crate::im::telegram::answer_telegram_callback_query(
            &cfg,
            &cb.callback_query_id,
            "该审批请求不存在或已过期",
            allow_private,
        )
        .await;
        return;
    };
    if row.im_channel_id.as_deref() != Some(channel_id)
        || row.im_chat_id.as_deref() != Some(cb.chat_id.as_str())
    {
        let _ = crate::im::telegram::answer_telegram_callback_query(
            &cfg,
            &cb.callback_query_id,
            "审批会话不匹配",
            allow_private,
        )
        .await;
        return;
    }
    let outcome = resolve_approval(
        state,
        &row.session_id,
        request_id,
        decision,
        None,
        &format!("telegram:{}", cb.sender_id),
        false,
    )
    .await;

    let toast = match &outcome {
        ResolveApprovalOutcome::Resolved { .. } => decision_badge_label(decision),
        ResolveApprovalOutcome::AlreadyResolved => "该请求已被处理",
        ResolveApprovalOutcome::NotFound => "请求不存在或已过期",
    };
    let _ = crate::im::telegram::answer_telegram_callback_query(
        &cfg,
        &cb.callback_query_id,
        toast,
        allow_private,
    )
    .await;
    if let ResolveApprovalOutcome::Resolved { row, .. } = outcome {
        update_dispatched_im_card(state, &row, decision).await;
    }
}

/// Handle a Feishu `card.action.trigger` callback and return synchronous Card JSON 2.0
/// `{ toast, card }` response payload for zero-flicker update over WS ACK or HTTP webhook.
pub async fn handle_feishu_card_action(
    state: &Arc<AppState>,
    channel_id: &str,
    action: crate::im::feishu::FeishuCardAction,
) -> Value {
    let toast = |typ: &str, msg: &str| {
        json!({
            "toast": {
                "type": typ,
                "content": msg,
            }
        })
    };
    let Some(cfg) = state.im.store.get(channel_id) else {
        return toast("error", "渠道未找到");
    };
    if !sender_authorized_for_channel(&cfg, &action.operator_open_id, &action.chat_id) {
        return toast("error", "无权审批该请求");
    }
    let Ok(Some(row)) = state.store.get_pending_approval(&action.request_id) else {
        return toast("warning", "审批请求已过期或不存在");
    };
    if row.im_channel_id.as_deref() != Some(channel_id)
        || (!action.chat_id.is_empty()
            && row.im_chat_id.as_deref() != Some(action.chat_id.as_str()))
    {
        return toast("error", "审批会话不匹配");
    }

    let outcome = resolve_approval(
        state,
        &row.session_id,
        &action.request_id,
        action.decision,
        None,
        &format!("feishu:{}", action.operator_open_id),
        false,
    )
    .await;

    match outcome {
        ResolveApprovalOutcome::Resolved { row, decision, .. } => {
            let approval = row.to_wire();
            let goal_title = row
                .goal_id
                .as_deref()
                .and_then(|gid| state.store.get_goal(gid).ok().flatten())
                .map(|g| g.title);
            let badge = decision_badge_label(decision);
            let updated_card = crate::im::feishu::build_feishu_approval_card(
                &approval,
                goal_title.as_deref(),
                Some(badge),
            );
            json!({
                "toast": {
                    "type": if decision == ApprovalDecision::Deny { "info" } else { "success" },
                    "content": badge,
                },
                "card": {
                    "type": "raw",
                    "data": updated_card,
                }
            })
        }
        ResolveApprovalOutcome::AlreadyResolved => toast("info", "该审批请求已被处理"),
        ResolveApprovalOutcome::NotFound => toast("warning", "审批请求已失效"),
    }
}

pub fn parse_telegram_callback_data(data: &str) -> Option<(ApprovalDecision, &str)> {
    let rest = data.strip_prefix("ap:")?;
    let (code, request_id) = rest.split_once(':')?;
    if request_id.is_empty() {
        return None;
    }
    let decision = match code {
        "1" => ApprovalDecision::AllowOnce,
        "s" => ApprovalDecision::AllowSession,
        "0" => ApprovalDecision::Deny,
        _ => return None,
    };
    Some((decision, request_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_reply_parser_handles_zh_and_en_decisions() {
        assert_eq!(
            parse_approval_text_reply("批准"),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            parse_approval_text_reply("允许！"),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            parse_approval_text_reply("Yes."),
            Some(ApprovalDecision::AllowOnce)
        );
        assert_eq!(
            parse_approval_text_reply("本会话允许"),
            Some(ApprovalDecision::AllowSession)
        );
        assert_eq!(
            parse_approval_text_reply("always"),
            Some(ApprovalDecision::AllowSession)
        );
        assert_eq!(
            parse_approval_text_reply("拒绝"),
            Some(ApprovalDecision::Deny)
        );
        assert_eq!(
            parse_approval_text_reply("deny"),
            Some(ApprovalDecision::Deny)
        );
        assert_eq!(parse_approval_text_reply("帮我查一下今天的天气"), None);
    }

    #[test]
    fn telegram_callback_data_roundtrip_stays_within_64_bytes() {
        let req_id = format!("apr_{}", uuid::Uuid::now_v7().simple());
        for (code, expected) in [
            ("1", ApprovalDecision::AllowOnce),
            ("s", ApprovalDecision::AllowSession),
            ("0", ApprovalDecision::Deny),
        ] {
            let data = format!("ap:{code}:{req_id}");
            assert!(data.len() <= 64, "telegram limit exceeded: {}", data.len());
            assert_eq!(
                parse_telegram_callback_data(&data),
                Some((expected, req_id.as_str()))
            );
        }
        assert_eq!(parse_telegram_callback_data("other:1:abc"), None);
    }
}

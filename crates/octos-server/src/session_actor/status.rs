//! What a session tells its user about itself: router failover and status
//! lines, the status line shown while a turn runs, the `/status` command, and
//! the token and thinking annotations of a reply.

use super::*;

/// Push this session's adaptive-router failovers to its chat (debounced) while turns run.
pub(super) async fn forward_router_failovers(
    mut rx: tokio::sync::broadcast::Receiver<FailoverEvent>,
    out_tx: mpsc::Sender<OutboundMessage>,
    session_key: SessionKey,
    channel: String,
    chat_id: String,
    profile_data_dir: std::path::PathBuf,
) {
    use tokio::sync::broadcast::error::RecvError;
    // Broadcast events are filtered by `originating_session_id`.
    let session_id = session_key.to_string();
    let mut last_push: Option<std::time::Instant> = None;
    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(skipped)) => {
                // Slow consumer fell behind — broadcast::Receiver
                // re-syncs on the next recv(). The router keeps publishing
                // either way; we just lose visibility on the older events.
                warn!(
                    session = %session_key,
                    skipped,
                    "failover forwarder lagged; broadcast channel skipped events"
                );
                continue;
            }
            Err(RecvError::Closed) => {
                debug!(
                    session = %session_key,
                    "failover broadcast closed; forwarder exiting"
                );
                break;
            }
        };

        // Strict per-session filter: drop None-originator events too.
        // None-originator means the publisher did not call
        // `with_router_context`, so we cannot prove the event belongs
        // to this session. Leaking it to every session on a shared
        // profile-scoped router was a real bug (codex review).
        let Some(ref originator) = event.originating_session_id else {
            debug!(
                session = %session_key,
                from = %event.from_provider,
                to = %event.to_provider,
                "skipping failover with no originator stamp"
            );
            continue;
        };
        if originator != &session_id {
            continue;
        }

        // #48a — OLP observability: every REAL lane switch of THIS session
        // appends a `fallback_switch` event row, best-effort, BEFORE the
        // client-notice debounce below (a suppressed notice must not
        // suppress the event row; other sessions' events were dropped above
        // and never reach this write).
        {
            let detail = format!(
                "router failover: {} -> {} ({}, {}ms)",
                event.from_provider, event.to_provider, event.reason, event.elapsed_ms
            );
            crate::obs_events::append_obs_event(
                &profile_data_dir,
                &crate::obs_events::ObsEvent::new("fallback_switch", &detail)
                    .session(Some(&session_id))
                    .model_lane(Some(&event.to_provider)),
            );
        }

        // Debounce: at most one push per FAILOVER_PUSH_DEBOUNCE window.
        let now = std::time::Instant::now();
        if let Some(last) = last_push {
            if now.duration_since(last) < FAILOVER_PUSH_DEBOUNCE {
                debug!(
                    session = %session_key,
                    from = %event.from_provider,
                    to = %event.to_provider,
                    "skipping failover push under debounce"
                );
                continue;
            }
        }
        last_push = Some(now);

        let outbound = text_outbound(
            channel.clone(),
            chat_id.clone(),
            format_failover_push(&event),
            None,
            serde_json::json!({}),
        );
        if out_tx.send(outbound).await.is_err() {
            // Actor's outbound proxy was dropped — actor is shutting
            // down. Stop forwarding.
            debug!(
                session = %session_key,
                "outbound channel closed; failover forwarder exiting"
            );
            break;
        }
    }
}

/// One-or-two-line summary suitable for any bus channel:
///   "Adaptive routing: <mode> · provider <p> · qos=<bool> · lanes <k> · breakers <closed/open>"
pub(crate) fn format_router_status(router: &AdaptiveRouter) -> String {
    let status = router.adaptive_status();
    let provider = router.current_lane_key();
    let lane_scores = router.lane_scores();
    let breakers = router.breaker_states();

    let mut closed = 0usize;
    let mut open = 0usize;
    for state in breakers.values() {
        match state.as_str() {
            "open" => open += 1,
            // half_open and any future tri-states roll into the non-closed
            // tally so the operator sees something is up.
            "closed" => closed += 1,
            _ => open += 1,
        }
    }

    let lane_summary = if lane_scores.is_empty() {
        "(none)".to_string()
    } else {
        lane_scores
            .iter()
            .map(|(k, v)| format!("{k}={v:.2}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "Adaptive routing: `{mode}` mode · current provider `{provider}` · qos_ranking={qos} · lanes: {lane_summary} · breakers: {closed} closed / {open} open",
        mode = status.mode,
        qos = status.qos_ranking,
    )
}

/// Verbose multi-line dump for `/router metrics`. Renders as a fenced code
/// block so rich channels (Lark, Slack, Discord) show fixed-width columns
/// and plain channels still get readable text.
pub(crate) fn format_router_metrics(router: &AdaptiveRouter) -> String {
    let status = router.adaptive_status();
    let lane_scores = router.lane_scores();
    let breakers = router.breaker_states();
    let snapshots = router.metrics_snapshots();
    let current = router.current_lane_key();

    let mut out = String::new();
    out.push_str("**Router metrics**\n");
    out.push_str("```\n");
    out.push_str(&format!(
        "mode={mode}  qos_ranking={qos}  providers={count}  current={current}\n",
        mode = status.mode,
        qos = status.qos_ranking,
        count = status.provider_count,
    ));
    out.push_str("--\n");
    out.push_str("lane                                  score    breaker  latency_ms  ok    err\n");
    for (name, model, snap) in &snapshots {
        let lane = format!("{name}/{model}");
        let score = lane_scores.get(&lane).copied().unwrap_or(f64::NAN);
        let breaker = breakers.get(&lane).cloned().unwrap_or_else(|| "?".into());
        out.push_str(&format!(
            "{lane:<37} {score:>7.2}  {breaker:<7}  {latency:>10.0}  {ok:<4}  {err}\n",
            score = score,
            latency = snap.latency_ema_ms,
            ok = snap.success_count,
            err = snap.failure_count,
        ));
    }
    out.push_str("```");
    out
}

/// Build the bus push payload for a router failover. Kept as a free
/// function so the failover branch in `SessionActor::run` and the unit
/// test below share one format definition. Format mirrors the
/// [`RouterFailoverEvent`] protocol notice but compresses to one line for
/// chat channels:
///   "↺ Router failover: from `<from>` to `<to>` (`<reason>`, <ms>ms)"
pub(crate) fn format_failover_push(event: &FailoverEvent) -> String {
    format!(
        "↺ Router failover: from `{from}` to `{to}` (`{reason}`, {ms}ms)",
        from = event.from_provider,
        to = event.to_provider,
        reason = event.reason,
        ms = event.elapsed_ms,
    )
}

/// One turn's status bubble plus the forwarder that streams progress into it
/// (skipped when `require_edit` and the channel cannot edit messages).
#[allow(clippy::too_many_arguments)]
pub(super) fn start_turn_status(
    status_indicator: Option<&Arc<StatusComposer>>,
    agent: &Agent,
    stream_rx: crate::stream_reporter::StreamEventReceiver,
    chat_id: &str,
    prompt: &str,
    tracker: &Arc<TokenTracker>,
    voice_transcript: Option<String>,
    user_status_config: &UserStatusConfig,
    sender_user_id: &Option<String>,
    thread_id: &Option<String>,
    active_sessions: &Arc<RwLock<ActiveSessionStore>>,
    session_key: &SessionKey,
    require_edit: bool,
) -> (Option<ComposerHandle>, Option<JoinHandle<StreamResult>>) {
    let Some(si) = status_indicator else {
        return (None, None);
    };
    // Matrix app-reply hook: tools tagged "app_reply" produce GPU cards
    // that replace the agent's text reply on capable clients. When any
    // such tool is registered AND we're on matrix, suppress the persistent
    // status message and final streamed text after an app-reply succeeds.
    let app_reply_tools: Arc<HashSet<String>> = Arc::new(
        agent
            .tool_registry()
            .names_with_tag("app_reply")
            .into_iter()
            .collect(),
    );
    let persist_visible_status = si.channel().name() != "matrix" || app_reply_tools.is_empty();
    let status_handle = si.start_with_thread(
        chat_id.to_string(),
        prompt,
        Arc::clone(tracker),
        voice_transcript,
        user_status_config,
        sender_user_id.clone(),
        thread_id.clone(),
        persist_visible_status,
    );
    let channel = Arc::clone(si.channel());
    if require_edit && !channel.supports_edit() {
        return (Some(status_handle), None);
    }
    let forwarder = crate::stream_reporter::spawn_stream_forwarder(
        stream_rx,
        channel,
        chat_id.to_string(),
        Some(Arc::clone(&status_handle.cancelled)),
        Some(Arc::clone(&status_handle.status_msg_id)),
        Arc::clone(active_sessions),
        session_key.clone(),
        sender_user_id.clone(),
        Some(status_handle.operation_updater()),
        thread_id.clone(),
        app_reply_tools,
    );
    (Some(status_handle), Some(forwarder))
}

pub(super) fn status_config_summary(cfg: &UserStatusConfig) -> String {
    let mut lines = vec![
        "**Status Config**".to_string(),
        format!(
            "Greeting: {}",
            cfg.greeting_template.as_deref().unwrap_or("(none)")
        ),
        format!("Provider visible: {}", cfg.provider_visible),
        format!("Metrics visible: {}", cfg.metrics_visible),
        format!("Greeting duration: {}s", cfg.greeting_duration_secs),
    ];
    if let Some(ref words) = cfg.status_words {
        lines.push(format!("Words: {}", words.join(", ")));
    }
    if let Some(ref locale) = cfg.locale {
        lines.push(format!("Locale: {locale}"));
    }
    for custom in &cfg.custom_layers {
        lines.push(format!(
            "Custom layer `{}` (p={}): {}",
            custom.id, custom.priority, custom.content
        ));
    }
    lines.join("\n")
}

/// Apply a `/status <subcommand>`. `Ok(reply)` means the config changed and
/// must be saved; `Err(reply)` is a usage error that changes nothing.
pub(super) fn apply_status_command(
    cfg: &mut UserStatusConfig,
    args: &[&str],
) -> Result<String, String> {
    use crate::status_layers::{CustomLayerDef, LayerPolicy};
    let on_off = |usage: &str| match args.get(1).copied() {
        Some("on" | "true" | "1") => Ok(true),
        Some("off" | "false" | "0") => Ok(false),
        _ => Err(usage.to_string()),
    };
    let visible = |on: bool| if on { "visible" } else { "hidden" };
    match args[0] {
        "greeting" => {
            if args.len() < 2 {
                return Err("Usage: /status greeting <text>  (or /status greeting off)".into());
            }
            let text = args[1..].join(" ");
            if text == "off" || text == "none" {
                cfg.greeting_template = None;
                Ok("Greeting disabled.".into())
            } else {
                let reply = format!("Greeting set: {text}");
                cfg.greeting_template = Some(text);
                Ok(reply)
            }
        }
        "provider" => {
            cfg.provider_visible = on_off("Usage: /status provider on|off")?;
            Ok(format!("Provider layer: {}", visible(cfg.provider_visible)))
        }
        "metrics" => {
            cfg.metrics_visible = on_off("Usage: /status metrics on|off")?;
            Ok(format!("Metrics layer: {}", visible(cfg.metrics_visible)))
        }
        "words" => {
            if args.len() < 2 {
                return Err("Usage: /status words word1,word2,...".into());
            }
            let words: Vec<String> = args[1..]
                .join(" ")
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if words.is_empty() {
                cfg.status_words = None;
                Ok("Status words reset to default.".into())
            } else {
                let reply = format!("Status words: {}", words.join(", "));
                cfg.status_words = Some(words);
                Ok(reply)
            }
        }
        "add" => {
            if args.len() < 4 {
                return Err("Usage: /status add <id> <priority> <text>".into());
            }
            let id = args[1].to_string();
            let priority: u8 = args[2]
                .parse()
                .map_err(|_| "Priority must be a number 0-255.".to_string())?;
            let content = args[3..].join(" ");
            let reply = format!("Added layer `{id}` (p={priority}): {content}");
            cfg.custom_layers.retain(|l| l.id != id);
            cfg.custom_layers.push(CustomLayerDef {
                id,
                priority,
                policy: LayerPolicy::Fixed,
                content,
            });
            Ok(reply)
        }
        "remove" => {
            let id = *args.get(1).ok_or("Usage: /status remove <id>")?;
            let before = cfg.custom_layers.len();
            cfg.custom_layers.retain(|l| l.id != id);
            Ok(if cfg.custom_layers.len() < before {
                format!("Removed layer `{id}`.")
            } else {
                format!("No custom layer `{id}` found.")
            })
        }
        "duration" => {
            let secs = args
                .get(1)
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or("Usage: /status duration <seconds>")?;
            cfg.greeting_duration_secs = secs;
            Ok(format!("Greeting duration: {secs}s"))
        }
        "locale" => {
            let loc = *args.get(1).ok_or("Usage: /status locale <en|zh|auto>")?;
            if loc == "auto" || loc == "off" {
                cfg.locale = None;
                Ok("Locale: auto-detect".into())
            } else {
                cfg.locale = Some(loc.to_string());
                Ok(format!("Locale: {loc}"))
            }
        }
        "reset" => {
            *cfg = UserStatusConfig::default();
            Ok("Status config reset to defaults.".into())
        }
        other => Err(format!(
            "Unknown status subcommand: {other}\n\
            Usage: /status [greeting|provider|metrics|words|add|remove|duration|locale|reset]"
        )),
    }
}

/// Strip `<think>...</think>` blocks that some models embed inline.
/// Collapses runs of 3+ newlines left behind to avoid blank gaps.
pub(super) fn strip_think_tags(s: &str) -> String {
    let mut result = s.to_string();
    while let Some(start) = result.find("<think>") {
        if let Some(end) = result[start..].find("</think>") {
            result.replace_range(start..start + end + "</think>".len(), "");
        } else {
            result.truncate(start);
            break;
        }
    }
    result = crate::stream_reporter::strip_invoke_from_buffer(&result);
    // Collapse runs of 3+ newlines (left behind after stripping) to double newline
    while result.contains("\n\n\n") {
        result = result.replace("\n\n\n", "\n\n");
    }
    result.trim().to_string()
}

/// Format token count with K suffix for readability (e.g. 22173 → "22.2K").
pub(super) fn fmt_tokens(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}K", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Format annotation line: model · tokens in/out · duration
pub(super) fn format_annotation(model: &str, tok_in: u64, tok_out: u64, secs: u64) -> String {
    format!(
        "_{model} · {in_} in · {out_} out · {secs}s_",
        in_ = fmt_tokens(tok_in),
        out_ = fmt_tokens(tok_out),
    )
}

/// Format reasoning/thinking content for display, prepended to the response.
/// Truncates long reasoning to avoid flooding the channel.
pub(super) fn format_thinking_prefix(reasoning: Option<&str>) -> String {
    const MAX_THINKING_LEN: usize = 1000;
    match reasoning {
        Some(r) if !r.trim().is_empty() => {
            let trimmed = r.trim();
            let display = if trimmed.chars().count() > MAX_THINKING_LEN {
                let truncated: String = trimmed.chars().take(MAX_THINKING_LEN).collect();
                format!("{truncated}...")
            } else {
                trimmed.to_string()
            };
            format!("💭 *Thinking:*\n{display}\n\n---\n\n")
        }
        _ => String::new(),
    }
}

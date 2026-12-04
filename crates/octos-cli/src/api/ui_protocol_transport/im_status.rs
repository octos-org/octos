//! UPCR-2026-R0181A057 (`im/status/get`): the in-memory, redacted IM status
//! registry `start_serve_im` feeds and the handler reads. Recording is
//! append-only observation; the query NEVER triggers a poll, probe send,
//! redelivery, config reload or write.
use super::im_bridge::ImChannelId;
use super::{AppState, RpcError, WsConnection, json, send_aux_rpc_result, send_rpc_error};
use chrono::{DateTime, Utc};
use octos_ui_protocol::ui_protocol::{ImBotState, ImBotStatus, ImStatusBinding, ImStatusError};
use octos_ui_protocol::ui_protocol::{ImStatusGetParams, methods};
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

/// One poll cycle: the long-poll wait plus a beat. Unreachable = no
/// successful poll for three cycles (UPCR-2026-R0181A057).
pub(crate) const REACHABILITY_WINDOW: Duration = Duration::from_secs(3 * (30 + 2));

#[derive(Clone)]
pub(crate) struct BotStatusRecord {
    pub platform: String,
    pub account_label: String,
    /// `(profile_id, target_label)` per binding, for server-side scoping.
    pub bindings: Vec<(String, String)>,
    pub started_at: DateTime<Utc>,
    pub last_poll_ok_at: Option<DateTime<Utc>>,
    pub last_received_at: Option<DateTime<Utc>>,
    pub last_sent_at: Option<DateTime<Utc>>,
    pub unconfirmed_outbound: u64,
    pub last_error: Option<(DateTime<Utc>, String)>,
}

#[derive(Clone, Default)]
pub struct ImStatusRegistry {
    records: Arc<StdMutex<HashMap<String, BotStatusRecord>>>,
}

impl ImStatusRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, BotStatusRecord>> {
        self.records.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn key(id: &ImChannelId<impl Display>) -> String {
        format!("{}:{}", id.platform, id.bot)
    }

    pub(crate) fn register(&self, id: &ImChannelId<impl Display>, bindings: Vec<(String, String)>) {
        self.lock().insert(
            Self::key(id),
            BotStatusRecord {
                platform: id.platform.clone(),
                account_label: format!(
                    "{}{}",
                    id.platform,
                    masked_target_label(&id.bot.to_string())
                ),
                bindings,
                started_at: Utc::now(),
                last_poll_ok_at: None,
                last_received_at: None,
                last_sent_at: None,
                unconfirmed_outbound: 0,
                last_error: None,
            },
        );
    }

    /// A poll succeeded — even an empty one proves transport health, so this
    /// updates no message timestamps.
    pub(crate) fn poll_ok(&self, id: &ImChannelId<impl Display>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_poll_ok_at = Some(Utc::now());
        }
    }

    pub(crate) fn transport_error(&self, id: &ImChannelId<impl Display>, code: &str) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_error = Some((Utc::now(), code.to_owned()));
        }
    }

    pub(crate) fn received(&self, id: &ImChannelId<impl Display>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_received_at = Some(Utc::now());
        }
    }

    pub(crate) fn sent(&self, id: &ImChannelId<impl Display>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_sent_at = Some(Utc::now());
        }
    }

    pub(crate) fn unconfirmed(&self, id: &ImChannelId<impl Display>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.unconfirmed_outbound += 1;
        }
    }

    /// The redacted snapshot, scoped to `profile_id` when given: only bots
    /// with a binding on that profile, with other profiles' bindings,
    /// errors and counts filtered out server-side.
    pub(crate) fn snapshot(&self, profile_id: Option<&str>) -> Vec<ImBotStatus> {
        let now = Utc::now();
        self.lock()
            .values()
            .filter(|record| {
                profile_id
                    .is_none_or(|profile| record.bindings.iter().any(|(owner, _)| owner == profile))
            })
            .map(|record| {
                let bindings = record
                    .bindings
                    .iter()
                    .filter(|(owner, _)| profile_id.is_none_or(|p| owner == p))
                    .map(|(_, label)| ImStatusBinding {
                        target_label: label.clone(),
                    })
                    .collect::<Vec<_>>();
                // Reachability from observed times only (UPCR-2026-R0181A057):
                // no poll succeeds for three cycles and the bot is lost.
                let window = chrono::Duration::from_std(REACHABILITY_WINDOW)
                    .unwrap_or_else(|_| chrono::Duration::seconds(96));
                let state = match record.last_poll_ok_at {
                    _ if record.platform == "feishu" => match &record.last_error {
                        Some((_, code)) if code == "callback_stopped" => ImBotState::Unreachable,
                        _ => ImBotState::Ok,
                    },
                    None if now - record.started_at <= window => ImBotState::Connecting,
                    None => ImBotState::Unreachable,
                    Some(ok) if now - ok > window => ImBotState::Unreachable,
                    Some(ok) => match record.last_error {
                        Some((at, _)) if at > ok => ImBotState::Error,
                        _ => ImBotState::Ok,
                    },
                };
                // BH3GEI r2: activity timestamps, counters and the error are
                // BOT-WIDE — a profile-scoped caller must not observe
                // another profile's traffic through them. Scoped snapshots
                // expose connectivity (state + own bindings) only.
                let scoped = profile_id.is_some();
                ImBotStatus {
                    platform: record.platform.clone(),
                    account_label: record.account_label.clone(),
                    state,
                    bindings,
                    last_received_at: if scoped {
                        None
                    } else {
                        record.last_received_at
                    },
                    last_sent_at: if scoped { None } else { record.last_sent_at },
                    unconfirmed_outbound_count: if scoped {
                        0
                    } else {
                        record.unconfirmed_outbound
                    },
                    last_error: if scoped {
                        None
                    } else {
                        record.last_error.as_ref().map(|(at, code)| ImStatusError {
                            at: *at,
                            code: code.clone(),
                        })
                    },
                }
            })
            .collect()
    }
}

/// A masked binding target: the raw session identifier never leaves the
/// server — only its last four characters (BH3GEI r2).
pub(crate) fn masked_target_label(target: &str) -> String {
    match target.char_indices().rev().nth(3) {
        Some((start, _)) if start > 0 => format!("…{}", &target[start..]),
        _ => "…".into(),
    }
}

/// `im/status/get` (UPCR-2026-R0181A057): the redacted snapshot the caller is
/// authorized to see. Global needs admin authority (no profile-scoped
/// connection); a profile connection sees only its own bindings.
pub(crate) async fn handle_im_status_get(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    id: String,
    params: ImStatusGetParams,
) {
    let method = methods::IM_STATUS_GET;
    match params.scope.as_deref() {
        None | Some("global") => {}
        Some(other) => {
            let _ = send_rpc_error(
                ws,
                Some(id),
                RpcError::invalid_params(format!(
                    "{method}: unknown scope {other:?} (absent or \"global\")"
                ))
                .with_data(json!({ "kind": "invalid_params" })),
            );
            return;
        }
    }
    if params.scope.as_deref() == Some("global") && connection_profile_id.is_some() {
        let _ = send_rpc_error(
            ws,
            Some(id),
            RpcError::permission_denied(format!(
                "{method}: the global scope needs admin authority"
            ))
            .with_data(json!({ "kind": "im_status_scope_forbidden" })),
        );
        return;
    }
    let bots = state.im_status.snapshot(connection_profile_id);
    send_aux_rpc_result(
        ws,
        id,
        method,
        json!({
            "observed_at": Utc::now(),
            "config_display_path": state.config_path.as_ref().map(|path| display_path(path)),
            "bots": bots,
        }),
    );
}

/// A display-safe config location: the home prefix collapses to `~`, and
/// anything else shows as the file name only.
fn display_path(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        if let Some(rest) = text.strip_prefix(home.as_ref()) {
            return format!("~{rest}");
        }
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or(text)
}

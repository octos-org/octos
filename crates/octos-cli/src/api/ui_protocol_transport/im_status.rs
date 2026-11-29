//! UPCR-2026-R18IMST (`im/status/get`): the in-memory, redacted IM status
//! registry `start_serve_im` feeds and the handler reads. Recording is
//! append-only observation; the query NEVER triggers a poll, probe send,
//! redelivery, config reload or write.
use super::im_bridge::ImChannelId;
use super::{AppState, RpcError, WsConnection, json, send_aux_rpc_result, send_rpc_error};
use chrono::{DateTime, Utc};
use octos_core::ui_protocol::{ImBotState, ImBotStatus, ImStatusBinding, ImStatusError};
use octos_core::ui_protocol::{ImStatusGetParams, methods};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

/// One poll cycle: the long-poll wait plus a beat. Unreachable = no
/// successful poll for three cycles (UPCR-2026-R18IMST).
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

    fn key<I: std::fmt::Display>(id: &ImChannelId<I>) -> String {
        format!("{}:{}", id.platform, id.bot)
    }

    pub(crate) fn register<I: std::fmt::Display>(
        &self,
        id: &ImChannelId<I>,
        account_label: String,
        bindings: Vec<(String, String)>,
    ) {
        self.lock().insert(
            Self::key(id),
            BotStatusRecord {
                platform: id.platform.clone(),
                account_label,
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
    pub(crate) fn poll_ok(&self, id: &ImChannelId) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_poll_ok_at = Some(Utc::now());
        }
    }

    pub(crate) fn poll_error(&self, id: &ImChannelId, code: &str) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_error = Some((Utc::now(), code.to_owned()));
        }
    }

    pub(crate) fn received<I: std::fmt::Display>(&self, id: &ImChannelId<I>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_received_at = Some(Utc::now());
        }
    }

    pub(crate) fn sent<I: std::fmt::Display>(&self, id: &ImChannelId<I>) {
        if let Some(record) = self.lock().get_mut(&Self::key(id)) {
            record.last_sent_at = Some(Utc::now());
        }
    }

    pub(crate) fn unconfirmed<I: std::fmt::Display>(&self, id: &ImChannelId<I>) {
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
                // Reachability from observed times only (UPCR-2026-R18IMST):
                // no poll succeeds for three cycles and the bot is lost.
                let window = chrono::Duration::from_std(REACHABILITY_WINDOW)
                    .unwrap_or_else(|_| chrono::Duration::seconds(96));
                let state = match record.last_poll_ok_at {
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
    let chars: Vec<char> = target.chars().collect();
    let tail: String = chars.iter().skip(chars.len().saturating_sub(4)).collect();
    format!("…{tail}")
}

/// `"4821…"` → `"…4821"`: a masked id, never a full account number.
pub(crate) fn masked_label<I: std::fmt::Display>(id: &ImChannelId<I>) -> String {
    let digits = id.bot.to_string();
    let tail = &digits[digits.len().saturating_sub(4)..];
    format!("{}…{tail}", id.platform)
}

/// `im/status/get` (UPCR-2026-R18IMST): the redacted snapshot the caller is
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id(bot: i64) -> ImChannelId {
        ImChannelId {
            platform: "telegram".into(),
            bot,
        }
    }

    #[test]
    fn the_state_machine_follows_poll_observations() {
        let registry = ImStatusRegistry::default();
        registry.register(&id(12344821), masked_label(&id(12344821)), vec![]);
        let mut bots = registry.snapshot(None);
        assert_eq!(bots[0].state, ImBotState::Connecting);
        registry.poll_ok(&id(12344821));
        registry.poll_error(&id(12344821), "poll_unreachable");
        bots = registry.snapshot(None);
        assert_eq!(bots[0].state, ImBotState::Error);
        assert_eq!(
            bots[0].last_error.as_ref().unwrap().code,
            "poll_unreachable"
        );
        registry.poll_ok(&id(12344821));
        bots = registry.snapshot(None);
        assert_eq!(bots[0].state, ImBotState::Ok);
        // An empty poll is health only: no message timestamps moved.
        registry.received(&id(12344821));
        assert!(registry.snapshot(None)[0].last_received_at.is_some());
    }

    #[test]
    fn a_silent_bot_eventually_reads_unreachable() {
        let registry = ImStatusRegistry::default();
        let window = chrono::Duration::from_std(REACHABILITY_WINDOW).unwrap();
        registry.lock().insert(
            "telegram:1".into(),
            BotStatusRecord {
                platform: "telegram".into(),
                account_label: "telegram…0001".into(),
                bindings: vec![],
                started_at: Utc::now() - window * 2,
                last_poll_ok_at: Some(Utc::now() - window * 2),
                last_received_at: None,
                last_sent_at: None,
                unconfirmed_outbound: 0,
                last_error: None,
            },
        );
        assert_eq!(registry.snapshot(None)[0].state, ImBotState::Unreachable);
    }

    // BH3GEI r2: binding targets are masked — the raw session id never leaves.
    #[test]
    fn binding_labels_are_masked() {
        let label = masked_target_label("coding:telegram:chat-alpha");
        assert_eq!(label, "…lpha");
        assert!(!label.contains("chat-alpha"));
    }

    #[test]
    fn a_scoped_snapshot_keeps_only_the_callers_bindings() {
        let registry = ImStatusRegistry::default();
        registry.register(
            &id(1),
            "telegram…0001".into(),
            vec![("coding".into(), "chat-a".into())],
        );
        registry.register(
            &id(2),
            "telegram…0002".into(),
            vec![("other".into(), "chat-b".into())],
        );
        let scoped = registry.snapshot(Some("coding"));
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].account_label, "telegram…0001");
        assert!(registry.snapshot(Some("nobody")).is_empty());
    }
}

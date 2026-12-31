//! Native WeChat iLink transport (`ilinkai.weixin.qq.com`): QR code scan login,
//! in-process HTTP long-polling (`getupdates`), persistent `context_token` reply tracking,
//! and outbound replies — zero external bridge subprocess and zero third-party QR services.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::AppState;

use super::bridge::{
    InboundImMessage, OUTBOUND_TIMEOUT, build_safe_im_client, chunk_text, dispatch_inbound_message,
    read_json_bounded,
};
use super::media::OutboundFile;
use super::qr::{QrSvgPayload, encode_qr_svg};
use super::store::ImChannelConfig;

pub const DEFAULT_WECHAT_API_BASE: &str = "https://ilinkai.weixin.qq.com";
const LONG_POLL_TIMEOUT_SECS: u64 = 40;
const QR_POLL_TIMEOUT_SECS: u64 = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WechatQrStartResult {
    pub session_key: String,
    pub qrcode_url: String,
    pub qr: QrSvgPayload,
}

#[derive(Debug, Clone)]
pub struct WechatQrPollOutcome {
    pub status: String,
    pub bot_token: Option<String>,
    pub bot_id: Option<String>,
    pub base_url: Option<String>,
}

pub fn wechat_api_base(cfg: &ImChannelConfig) -> String {
    cfg.credentials
        .api_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_WECHAT_API_BASE)
        .to_string()
}

fn apply_wechat_headers(req: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    req.header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .header("AuthorizationType", "ilink_bot_token")
        .header("X-WECHAT-UIN", "MTIzNA==")
}

/// Request a fresh WeChat iLink login QR code and generate its local SVG vector matrix.
pub async fn qr_start(base_url: &str, allow_private: bool) -> Result<WechatQrStartResult> {
    let (client, base) = build_safe_im_client(base_url, allow_private, OUTBOUND_TIMEOUT).await?;
    let resp = client
        .get(format!("{base}/ilink/bot/get_bot_qrcode?bot_type=3"))
        .send()
        .await
        .map_err(|e| eyre!("failed to fetch WeChat login QR code: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("WeChat QR start failed (HTTP {status})");
    }
    let body = read_json_bounded(resp)
        .await
        .wrap_err("WeChat QR response is not valid JSON")?;
    let session_key = body
        .get("qrcode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("WeChat QR response missing `qrcode`"))?
        .to_string();
    let qrcode_url = body
        .get("qrcode_img_content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("WeChat QR response missing `qrcode_img_content`"))?
        .to_string();
    let qr = encode_qr_svg(&qrcode_url)?;
    Ok(WechatQrStartResult {
        session_key,
        qrcode_url,
        qr,
    })
}

/// Poll WeChat iLink QR scan status (`wait` | `scaned` | `confirmed` | `expired`).
pub async fn qr_poll(
    base_url: &str,
    session_key: &str,
    allow_private: bool,
) -> Result<WechatQrPollOutcome> {
    let (client, base) = build_safe_im_client(
        base_url,
        allow_private,
        Duration::from_secs(QR_POLL_TIMEOUT_SECS),
    )
    .await?;
    let encoded: String = percent_encoding::utf8_percent_encode(
        session_key.trim(),
        percent_encoding::NON_ALPHANUMERIC,
    )
    .to_string();
    let url = format!("{base}/ilink/bot/get_qrcode_status?qrcode={encoded}");
    let resp = match client
        .get(&url)
        .header("iLink-App-ClientVersion", "1")
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) if err.is_timeout() => {
            return Ok(WechatQrPollOutcome {
                status: "wait".to_string(),
                bot_token: None,
                bot_id: None,
                base_url: None,
            });
        }
        Err(err) => return Err(eyre!("WeChat QR status poll failed: {}", err.without_url())),
    };
    let status_code = resp.status();
    if !status_code.is_success() {
        bail!("WeChat QR poll failed (HTTP {status_code})");
    }
    let body = read_json_bounded(resp)
        .await
        .wrap_err("WeChat QR poll response is not valid JSON")?;
    let raw_status = body
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("wait")
        .to_string();
    let normalized_status = if raw_status == "scaned" {
        "scanned".to_string()
    } else {
        raw_status
    };
    let bot_token = body
        .get("bot_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let bot_id = body
        .get("ilink_bot_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let confirmed_base = body
        .get("baseurl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(ToOwned::to_owned);

    Ok(WechatQrPollOutcome {
        status: normalized_status,
        bot_token,
        bot_id,
        base_url: confirmed_base,
    })
}

/// Parse one inbound message entry from a WeChat `getupdates` `msgs[]` array.
pub fn parse_wechat_msg(msg: &Value) -> Option<InboundImMessage> {
    if msg.get("message_type").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let sender = msg
        .get("from_user_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let ctx_token = msg
        .get("context_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let msg_id = msg
        .get("message_id")
        .map(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| v.to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("wx_{}", uuid::Uuid::now_v7().simple()));

    let mut parts = Vec::new();
    if let Some(items) = msg.get("item_list").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_u64) {
                Some(1) => {
                    if let Some(t) = item
                        .pointer("/text_item/text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(t.to_string());
                    }
                }
                Some(3) => {
                    // WeChat iLink voice item often carries server-side speech-to-text in `voice_item.text`.
                    if let Some(t) = item
                        .pointer("/voice_item/text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(format!("[Voice message transcript]: {t}"));
                    }
                }
                Some(2) => {
                    parts.push("[WeChat image received]".to_string());
                }
                Some(4) => {
                    let fname = item
                        .pointer("/file_item/file_name")
                        .and_then(Value::as_str)
                        .unwrap_or("attachment");
                    parts.push(format!("[WeChat file received: {fname}]"));
                }
                _ => {}
            }
        }
    }

    let text = parts.join("\n").trim().to_string();
    if text.is_empty() {
        return None;
    }

    Some(InboundImMessage {
        event_id: format!("wx_{msg_id}"),
        chat_id: sender.clone(),
        chat_title: None,
        sender_id: sender,
        sender_name: None,
        text,
        is_group: false,
        mentioned_bot: true,
        reply_to_message_id: Some(msg_id),
        thread_ts: None,
        context_token: ctx_token,
        pending_media: Vec::new(),
    })
}

/// Native in-process WeChat iLink long-polling task (replaces the standalone `wechat-bridge`).
pub async fn run_wechat_poller(
    state: Arc<AppState>,
    channel_id: String,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let poll_timeout = Duration::from_secs(LONG_POLL_TIMEOUT_SECS + 10);
    let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
    let mut cursor = String::new();
    let mut backoff_secs = 2u64;
    state
        .im
        .store
        .set_connection_state(&channel_id, "polling", true);
    info!(channel_id = %channel_id, "WeChat iLink long-poller started");

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let Some(cfg) = state.im.store.get(&channel_id) else {
            break;
        };
        if !cfg.enabled || !cfg.polling_enabled {
            break;
        }
        let Some(token) = cfg
            .credentials
            .bot_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            state
                .im
                .store
                .set_connection_state(&channel_id, "disconnected", false);
            break;
        };
        let raw_base = wechat_api_base(&cfg);
        let (client, base) =
            match build_safe_im_client(&raw_base, allow_private, poll_timeout).await {
                Ok(pair) => pair,
                Err(err) => {
                    state
                        .im
                        .store
                        .record_error(&channel_id, format!("WeChat poll blocked: {err}"));
                    state
                        .im
                        .store
                        .set_connection_state(&channel_id, "error", false);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
        let body = json!({
            "get_updates_buf": cursor,
            "base_info": { "channel_version": "1.0.0" }
        });

        let req = apply_wechat_headers(
            client
                .post(format!("{base}/ilink/bot/getupdates"))
                .timeout(Duration::from_secs(LONG_POLL_TIMEOUT_SECS)),
            &token,
        )
        .json(&body);

        let resp = tokio::select! {
            r = req.send() => r,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        match resp {
            Ok(r) if r.status().is_success() => {
                backoff_secs = 2;
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "polling", true);
                let Ok(data) = read_json_bounded(r).await else {
                    continue;
                };
                if let Some(new_buf) = data
                    .get("get_updates_buf")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    cursor = new_buf.to_string();
                }

                let errcode = data.get("errcode").and_then(Value::as_i64).unwrap_or(0);
                if errcode == -14 {
                    cursor.clear();
                    state.im.store.record_error(
                        &channel_id,
                        "WeChat session expired (-14); please re-scan QR code".to_string(),
                    );
                    state
                        .im
                        .store
                        .set_connection_state(&channel_id, "error", false);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                } else if errcode != 0 {
                    state
                        .im
                        .store
                        .record_error(&channel_id, format!("WeChat getupdates errcode={errcode}"));
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }

                if let Some(msgs) = data.get("msgs").and_then(Value::as_array) {
                    for raw in msgs {
                        if let Some(inbound) = parse_wechat_msg(raw) {
                            let st = state.clone();
                            let cid = channel_id.clone();
                            tokio::spawn(async move {
                                if let Err(err) =
                                    dispatch_inbound_message(&st, &cid, inbound, true).await
                                {
                                    warn!(channel_id = %cid, error = %err, "WeChat IM turn failed");
                                }
                            });
                        }
                    }
                }
            }
            Ok(r) => {
                let status = r.status();
                state
                    .im
                    .store
                    .record_error(&channel_id, format!("WeChat getupdates HTTP {status}"));
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(30);
            }
            Err(err) if err.is_timeout() => {
                // Normal long-poll idle timeout; continue immediately.
                continue;
            }
            Err(err) => {
                state.im.store.record_error(
                    &channel_id,
                    format!("WeChat poll failed: {}", err.without_url()),
                );
                state
                    .im
                    .store
                    .set_connection_state(&channel_id, "error", false);
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }

    state
        .im
        .store
        .set_connection_state(&channel_id, "disconnected", false);
}

/// Send a reply message over WeChat iLink using the chat's `context_token`.
pub async fn send_wechat_reply(
    cfg: &ImChannelConfig,
    chat_id: &str,
    context_token: Option<&str>,
    reply: &str,
    files: &[OutboundFile],
    allow_private: bool,
) -> Result<()> {
    let token = cfg
        .credentials
        .bot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| eyre!("WeChat `bot_token` is not configured (scan QR code first)"))?;
    let raw_base = wechat_api_base(cfg);
    let (client, base) = build_safe_im_client(&raw_base, allow_private, OUTBOUND_TIMEOUT).await?;
    let ctx = context_token.unwrap_or("");

    let mut full_text = reply.trim().to_string();
    if !files.is_empty() {
        let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
        if !full_text.is_empty() {
            full_text.push_str("\n\n");
        }
        full_text.push_str(&format!("[Workspace deliverables: {}]", names.join(", ")));
    }
    if full_text.is_empty() {
        return Ok(());
    }

    for part in chunk_text(&full_text, 2000) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let client_id = format!("octos-{nanos:016x}");
        let body = json!({
            "msg": {
                "from_user_id": "",
                "to_user_id": chat_id,
                "client_id": client_id,
                "message_type": 2,
                "message_state": 2,
                "item_list": [{ "type": 1, "text_item": { "text": part } }],
                "context_token": ctx,
            },
            "base_info": { "channel_version": "1.0.0" }
        });
        let resp =
            apply_wechat_headers(client.post(format!("{base}/ilink/bot/sendmessage")), token)
                .json(&body)
                .send()
                .await
                .map_err(|e| eyre!("WeChat sendmessage request failed: {}", e.without_url()))?;
        let status = resp.status();
        let val = read_json_bounded(resp).await.unwrap_or_default();
        let errcode = val.get("errcode").and_then(Value::as_i64).unwrap_or(0);
        if !status.is_success() || errcode != 0 {
            bail!("WeChat sendmessage failed (HTTP {status}, errcode {errcode})");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn parse_wechat_msg_extracts_text_voice_and_context_token() {
        let raw = json!({
            "message_type": 1,
            "from_user_id": "wxid_alice@im.wechat",
            "context_token": "ctx_tok_999",
            "message_id": 12345,
            "item_list": [
                { "type": 1, "text_item": { "text": "帮我看看今天的日程" } }
            ]
        });
        let msg = parse_wechat_msg(&raw).expect("parsed wechat msg");
        assert_eq!(msg.chat_id, "wxid_alice@im.wechat");
        assert_eq!(msg.context_token.as_deref(), Some("ctx_tok_999"));
        assert_eq!(msg.text, "帮我看看今天的日程");

        let voice = json!({
            "message_type": 1,
            "from_user_id": "wxid_bob@im.wechat",
            "context_token": "ctx_v",
            "message_id": 12346,
            "item_list": [
                { "type": 3, "voice_item": { "text": "发一份周报" } }
            ]
        });
        let vmsg = parse_wechat_msg(&voice).expect("parsed voice");
        assert!(vmsg.text.contains("发一份周报"));
    }

    #[tokio::test]
    async fn loopback_wechat_qr_login_and_long_poll_reply() {
        let poll_hits = Arc::new(AtomicUsize::new(0));
        let sent_msgs = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
        let updates_sent = Arc::new(AtomicUsize::new(0));

        let poll_hits_c = poll_hits.clone();
        let sent_msgs_c = sent_msgs.clone();
        let updates_sent_c = updates_sent.clone();

        let app = Router::new()
            .route(
                "/ilink/bot/get_bot_qrcode",
                get(|| async {
                    Json(json!({
                        "qrcode": "qr_sess_1",
                        "qrcode_img_content": "https://liteapp.weixin.qq.com/q/test?id=1"
                    }))
                }),
            )
            .route(
                "/ilink/bot/get_qrcode_status",
                get(move || {
                    let hits = poll_hits_c.clone();
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({ "status": "scaned" }))
                        } else {
                            Json(json!({
                                "status": "confirmed",
                                "bot_token": "ilink_secret_tok",
                                "ilink_bot_id": "bot_wx_42"
                            }))
                        }
                    }
                }),
            )
            .route(
                "/ilink/bot/getupdates",
                post(move || {
                    let count = updates_sent_c.clone();
                    async move {
                        let n = count.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({
                                "errcode": 0,
                                "get_updates_buf": "cur_1",
                                "msgs": [{
                                    "message_type": 1,
                                    "from_user_id": "alice@im.wechat",
                                    "context_token": "ctx_abc",
                                    "message_id": 77,
                                    "item_list": [{ "type": 1, "text_item": { "text": "ping wechat" } }]
                                }]
                            }))
                        } else {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            Json(json!({ "errcode": 0, "get_updates_buf": "cur_1", "msgs": [] }))
                        }
                    }
                }),
            )
            .route(
                "/ilink/bot/sendmessage",
                post(move |Json(body): Json<Value>| {
                    let sent = sent_msgs_c.clone();
                    async move {
                        sent.lock().await.push(body);
                        Json(json!({ "errcode": 0 }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");

        // 1. QR start + poll
        let started = qr_start(&base, true).await.unwrap();
        assert_eq!(started.session_key, "qr_sess_1");
        assert!(started.qr.view_box_size >= 29);

        let scanned = qr_poll(&base, &started.session_key, true).await.unwrap();
        assert_eq!(scanned.status, "scanned");
        let confirmed = qr_poll(&base, &started.session_key, true).await.unwrap();
        assert_eq!(confirmed.status, "confirmed");
        assert_eq!(confirmed.bot_token.as_deref(), Some("ilink_secret_tok"));
        assert_eq!(confirmed.bot_id.as_deref(), Some("bot_wx_42"));

        // 2. Long-poll inbound -> stub turn -> outbound sendmessage with context_token
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(octos_store::Store::open(dir.path()).unwrap());
        let backend = Arc::new(crate::backend::StubTurnBackend::new());
        let cfg = crate::ServerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            true,
            dir.path().to_path_buf(),
        );
        let state = crate::AppState::new(cfg, store, backend);
        let ch = state
            .im
            .store
            .insert(super::super::store::ImChannelConfig {
                id: "im_wx_test".into(),
                owner_user_id: "solo".into(),
                profile_id: "solo".into(),
                provider: super::super::store::ImProvider::Wechat,
                name: "My WeChat".into(),
                enabled: true,
                workspace_root: dir.path().to_string_lossy().to_string(),
                permission_profile: octos_ui_protocol::PermissionProfile::Sandbox,
                require_mention_in_groups: true,
                polling_enabled: true,
                allowed_senders: vec![],
                credentials: super::super::store::ImCredentials {
                    bot_token: confirmed.bot_token,
                    app_id: confirmed.bot_id,
                    api_base_url: Some(base),
                    ..Default::default()
                },
                recent_chats: vec![],
                generation: 1,
                webhook_secret_path: "secret".into(),
                created_at: 0,
                updated_at: 0,
            })
            .unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let runner = tokio::spawn(run_wechat_poller(state.clone(), ch.id.clone(), sd_rx));

        for _ in 0..40 {
            if !sent_msgs.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let msgs = sent_msgs.lock().await.clone();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["msg"]["to_user_id"], "alice@im.wechat");
        assert_eq!(msgs[0]["msg"]["context_token"], "ctx_abc");
        assert!(
            msgs[0]["msg"]["item_list"][0]["text_item"]["text"]
                .as_str()
                .unwrap()
                .contains("ping wechat")
        );
        // Persisted context_token must be stored for future proactive Goal pushes
        assert_eq!(
            state
                .im
                .store
                .latest_context_token(&ch.id, "alice@im.wechat")
                .as_deref(),
            Some("ctx_abc")
        );

        let _ = sd_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), runner).await;
        server.abort();
    }
}

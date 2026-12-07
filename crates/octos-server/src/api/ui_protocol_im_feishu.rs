//! Feishu direct text messages enter through a signed callback on a dedicated
//! loopback port. Only the tool-safe external Chat bridge admits a turn.
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, Utc};
use octos_bus::feishu_channel::{FeishuChannel, feishu_group_mention, signed_webhook};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use super::im_bridge::{ImChannel, ImChannelId, ImMessage, ImSender, ServeImBridge};

pub(super) const API: &str = "https://open.feishu.cn/open-apis";

pub(super) struct FeishuBot {
    pub id: ImChannelId<String>,
    pub api: FeishuChannel,
    pub shutdown: CancellationToken,
}

#[async_trait::async_trait]
impl ImChannel<String> for FeishuBot {
    fn id(&self) -> ImChannelId<String> {
        self.id.clone()
    }

    async fn notify(
        &self,
        chat: String,
        text: &str,
    ) -> octos_store::notification_outbox::SendResult {
        use octos_store::notification_outbox::SendResult;
        if self.shutdown.is_cancelled() {
            return SendResult::Disconnected;
        }
        match self.api.send_text_to_chat(&chat, text).await {
            Ok(true) => SendResult::Confirmed,
            Ok(false) => SendResult::ProviderRefused,
            Err(_) => SendResult::Unconfirmed,
        }
    }

    async fn send(&self, _chat: String, text: &str, parent: Option<String>) -> eyre::Result<()> {
        let parent = parent.ok_or_else(|| eyre::eyre!("Feishu reply requires a message id"))?;
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => Err(eyre::eyre!("Feishu bot stopped")),
            result = self.api.reply_text(&parent, text) => result,
        }
    }
}

pub(super) fn valid_id(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

struct Callback {
    bot: Arc<FeishuBot>,
    bot_open_id: tokio::sync::OnceCell<String>,
    key: String,
    token: String,
    bridge: Arc<ServeImBridge<String>>,
    turns: Arc<super::external_turns::ExternalTurns>,
}

pub(super) fn router(
    bot: Arc<FeishuBot>,
    key: String,
    token: String,
    bridge: Arc<ServeImBridge<String>>,
    turns: Arc<super::external_turns::ExternalTurns>,
) -> Router {
    Router::new()
        .route("/webhook/event", post(receive))
        .with_state(Arc::new(Callback {
            bot,
            bot_open_id: Default::default(),
            key,
            token,
            bridge,
            turns,
        }))
}

async fn receive(
    State(callback): State<Arc<Callback>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    signed_webhook(&callback.key, &callback.token, headers, body, |event| {
        callback.dispatch(event)
    })
    .await
}

impl Callback {
    async fn dispatch(&self, event: Value) -> Response {
        let app = self.bot.id.bot.as_str();
        if event.pointer("/header/app_id").and_then(Value::as_str) != Some(app) {
            return StatusCode::FORBIDDEN.into_response();
        }
        if event.pointer("/header/event_type").and_then(Value::as_str)
            == Some("im.message.receive_v1")
        {
            if event
                .pointer("/event/message/chat_type")
                .and_then(Value::as_str)
                == Some("group")
            {
                if event
                    .pointer("/event/message/mentions")
                    .and_then(Value::as_array)
                    .is_some_and(|mentions| !mentions.is_empty())
                {
                    let Ok(bot_id) = self
                        .bot_open_id
                        .get_or_try_init(|| self.bot.api.bot_open_id())
                        .await
                    else {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    };
                    if let Some((tenant, message)) = feishu_group_mention(&event, app, bot_id) {
                        let installation = octos_store::im_group_bindings::Installation {
                            platform: octos_store::im_group_bindings::Platform::Feishu,
                            bot: app.into(),
                            tenant: Some(tenant),
                        };
                        let bot = self.bot.clone();
                        let parent = message.message_id.clone();
                        let thread = message.topic_id.is_some();
                        if let Err(error) = self
                            .turns
                            .receive_group(installation, message, move |text| async move {
                                bot.api.reply_group_text(&parent, &text, thread).await
                            })
                            .await
                        {
                            tracing::warn!(%error, "Feishu group message unavailable");
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                    }
                }
                return Json(json!({ "code": 0 })).into_response();
            }
            let Some(message) = direct_message(&event) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            tokio::select! {
                biased;
                _ = self.bot.shutdown.cancelled() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                _ = self.bridge.handle_with_tenant(message, private_tenant(&event)) => {}
            }
        }
        Json(json!({ "code": 0 })).into_response()
    }
}

fn private_tenant(event: &Value) -> Option<String> {
    let tenant = event.pointer("/header/tenant_key")?.as_str()?;
    (tenant.len() <= 256
        && valid_id(tenant, "")
        && event.pointer("/event/sender/tenant_key")?.as_str()? == tenant)
        .then(|| tenant.to_owned())
}

fn direct_message(event: &Value) -> Option<ImMessage<String>> {
    let sender = event.pointer("/event/sender")?;
    let message = event.pointer("/event/message")?;
    let chat = message["chat_id"]
        .as_str()
        .filter(|id| valid_id(id, "oc_"))?;
    let id = message["message_id"]
        .as_str()
        .filter(|id| valid_id(id, "om_"))?;
    let sender_id = sender.pointer("/sender_id/open_id")?.as_str()?;
    let is_person = sender["sender_type"] == "user" && valid_id(sender_id, "ou_");
    let is_text = message["message_type"] == "text";
    let text = if is_text {
        let content: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
        content["text"].as_str()?.to_owned()
    } else {
        String::new()
    };
    Some(ImMessage {
        chat: chat.into(),
        direct: message["chat_type"] == "p2p",
        sender: if is_person {
            ImSender::Person(sender_id.into())
        } else {
            ImSender::Bot(sender_id.into())
        },
        message_id: Some(id.into()),
        sent_at: message["create_time"]
            .as_str()
            .and_then(|ts| ts.parse::<i64>().ok())
            .and_then(DateTime::<Utc>::from_timestamp_millis),
        text,
        attachments: usize::from(!is_text),
    })
}

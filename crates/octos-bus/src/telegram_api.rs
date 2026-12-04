//! The Telegram Bot API's `getUpdates` and `sendMessage`, on the channels'
//! HTTP client, for a consumer that confirms each update itself (T-0663,
//! `docs/IM_REMOTE_CONTROL.md` §9).
//!
//! [`TelegramChannel`](crate::telegram_channel) polls through teloxide, which
//! confirms an update as soon as it has handed it on, and it turns a message
//! into an `InboundMessage` without the chat's type, the sender's kind or
//! the platform's time. `octos serve`'s IM bridge needs all three, and
//! confirms an update only once it has recorded what it did with it, so it
//! polls here. Nothing here needs the `telegram` feature.
//!
//! The bot's token is in every request path, so no URL leaves this module:
//! an error says what failed without one, and the client does not print its
//! token.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

/// Telegram's own Bot API server.
pub const API: &str = "https://api.telegram.org";

pub struct TelegramBotApi {
    http: reqwest::Client,
    /// `<api>/bot<token>`.
    base: String,
    token: String,
}

impl std::fmt::Debug for TelegramBotApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TelegramBotApi { .. }")
    }
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// No answer from the API: the request may still have taken effect.
    Unanswered(String),
    /// The API answered and refused: nothing took effect. Asked to slow
    /// down (429), it says how long to wait first.
    Refused {
        code: i64,
        description: String,
        retry_after: Option<Duration>,
    },
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unanswered(why) => write!(f, "no answer from Telegram: {why}"),
            Self::Refused {
                code, description, ..
            } => write!(f, "Telegram refused ({code}): {description}"),
        }
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub callback_query: Option<CallbackQuery>,
}

/// A button press on a message the bot sent.
#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    /// The platform's id of the press, which `answerCallbackQuery` wants.
    pub id: String,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub from: Option<User>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub message_id: i64,
    /// When the platform says it was sent, in Unix seconds.
    pub date: i64,
    pub chat: Chat,
    #[serde(default)]
    pub from: Option<User>,
    /// The chat the message was sent in the name of: an anonymous group
    /// admin's, or a channel's.
    #[serde(default)]
    pub sender_chat: Option<Chat>,
    /// Set on a text message only.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    entities: Vec<MessageEntity>,
    #[serde(default)]
    message_thread_id: Option<i64>,
    #[serde(default)]
    edit_date: Option<i64>,
    #[serde(default)]
    forward_origin: Option<Value>,
    #[serde(default)]
    forward_date: Option<i64>,
    #[serde(default)]
    is_automatic_forward: bool,
    #[serde(default)]
    quote: Option<Value>,
    #[serde(default)]
    external_reply: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct MessageEntity {
    #[serde(rename = "type")]
    kind: String,
    offset: usize,
    length: usize,
    #[serde(default)]
    user: Option<User>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Chat {
    pub id: i64,
    /// `private`, `group`, `supergroup` or `channel`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: i64,
    pub is_bot: bool,
    #[serde(default)]
    pub username: Option<String>,
}

impl Message {
    /// Inspect only entities attached to this message. Offsets are UTF-16
    /// code units, including when a surrogate pair precedes the mention.
    /// The receiving identity comes from the bot's own getMe response.
    pub fn group_mention(&self, bot: &User) -> Option<crate::im_group_message::GroupMessage> {
        if !bot.is_bot
            || !matches!(self.chat.kind.as_str(), "group" | "supergroup")
            || self.sender_chat.is_some()
            || self.edit_date.is_some()
            || self.forward_origin.is_some()
            || self.forward_date.is_some()
            || self.is_automatic_forward
            || self.quote.is_some()
            || self.external_reply.is_some()
        {
            return None;
        }
        let sender = self.from.as_ref().filter(|user| {
            !user.is_bot && user.id > 0 && ![777_000, 1_087_968_824, 136_817_688].contains(&user.id)
        })?;
        let text = self.text.as_deref()?;
        let username = bot.username.as_ref().map(|s| format!("@{s}"));
        let mention = self.entities.iter().find_map(|entity| {
            let end = entity.offset.checked_add(entity.length)?;
            let range = utf16_range(text, entity.offset, end)?;
            let matches = match entity.kind.as_str() {
                "mention" => username
                    .as_ref()
                    .is_some_and(|name| text[range.clone()].eq_ignore_ascii_case(name)),
                "text_mention" => entity
                    .user
                    .as_ref()
                    .is_some_and(|id| id.id == bot.id && id.is_bot),
                _ => false,
            };
            let quoted = self.entities.iter().any(|outer| {
                matches!(outer.kind.as_str(), "blockquote" | "expandable_blockquote")
                    && entity.offset < outer.offset.saturating_add(outer.length)
                    && end > outer.offset
            });
            (matches && !quoted).then_some(range)
        })?;
        let mut prompt = text.to_owned();
        prompt.replace_range(mention, "");
        let prompt = prompt.trim();
        if prompt.is_empty()
            || self.message_id <= 0
            || self.chat.id >= 0
            || self.message_thread_id.is_some_and(|id| id <= 0)
        {
            return None;
        }
        Some(crate::im_group_message::GroupMessage {
            group_id: self.chat.id.to_string(),
            group_label: self.chat.title.clone(),
            sender_id: sender.id.to_string(),
            message_id: self.message_id.to_string(),
            topic_id: self.message_thread_id.map(|id| id.to_string()),
            sent_at: chrono::DateTime::from_timestamp(self.date, 0)?,
            text: prompt.to_owned(),
        })
    }
}

fn utf16_range(text: &str, start: usize, end: usize) -> Option<std::ops::Range<usize>> {
    if start >= end {
        return None;
    }
    let mut units = 0;
    let mut from = None;
    for (index, ch) in text.char_indices().chain([(text.len(), '\0')]) {
        if units == start {
            from = Some(index);
        }
        if units == end {
            return Some(from?..index);
        }
        units += ch.len_utf16();
    }
    None
}

impl TelegramBotApi {
    /// The bot with `token`, on the Bot API server at `api`.
    pub fn new(api: &str, token: &str) -> Self {
        Self {
            http: crate::http_client::channel_http_client(),
            base: format!("{}/bot{token}", api.trim_end_matches('/')),
            token: token.to_owned(),
        }
    }

    pub async fn get_me(&self) -> Result<User, ApiError> {
        let account = self.call("getMe", json!({})).await?;
        serde_json::from_value::<User>(account)
            .ok()
            .filter(|user| user.is_bot && user.id > 0)
            .ok_or_else(|| ApiError::Unanswered("invalid Telegram bot identity".into()))
    }

    /// The messages not confirmed yet, from `offset` on, waiting up to
    /// `wait` for one. Asking from an offset confirms every update before
    /// it, so pass an update's id plus one only once done with it.
    pub async fn get_updates(&self, offset: i64, wait: Duration) -> Result<Vec<Update>, ApiError> {
        let body = json!({ "offset": offset, "timeout": wait.as_secs(), "allowed_updates": ["message", "callback_query"] });
        let Value::Array(updates) = self.call("getUpdates", body).await? else {
            return Err(ApiError::Unanswered(
                "getUpdates: the result is not a list".into(),
            ));
        };
        Ok(updates.into_iter().filter_map(read_update).collect())
    }

    /// Send `text` to `chat`, as HTML if `html`, as a reply to `reply_to`
    /// while that message still exists.
    pub async fn send_message(
        &self,
        chat: i64,
        text: &str,
        html: bool,
        reply_to: Option<i64>,
    ) -> Result<(), ApiError> {
        self.send_message_keyboard(chat, text, html, reply_to, &[])
            .await
            .map(drop)
    }

    pub async fn reply_to_group(
        &self,
        chat: i64,
        message: i64,
        topic: Option<i64>,
        text: &str,
    ) -> Result<(), ApiError> {
        let mut body = json!({
            "chat_id": chat,
            "text": text,
            "reply_parameters": {"message_id": message},
        });
        if let Some(topic) = topic {
            body["message_thread_id"] = json!(topic);
        }
        self.call("sendMessage", body).await?;
        Ok(())
    }

    /// [`Self::send_message`] with an inline keyboard (one `(label, callback
    /// data)` pair per button, one array per row), returning the sent
    /// message's id so it can be edited later. Telegram caps callback data
    /// at 64 bytes; the caller's data is far below that.
    pub async fn send_message_keyboard(
        &self,
        chat: i64,
        text: &str,
        html: bool,
        reply_to: Option<i64>,
        keyboard: &[Vec<(String, String)>],
    ) -> Result<i64, ApiError> {
        let mut body = json!({ "chat_id": chat, "text": text });
        if html {
            body["parse_mode"] = json!("HTML");
        }
        if let Some(message_id) = reply_to {
            body["reply_parameters"] =
                json!({ "message_id": message_id, "allow_sending_without_reply": true });
        }
        if !keyboard.is_empty() {
            let rows: Vec<Vec<Value>> = keyboard
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|(text, data)| json!({ "text": text, "callback_data": data }))
                        .collect::<Vec<Value>>()
                })
                .collect();
            body["reply_markup"] = json!({ "inline_keyboard": rows });
        }
        let result = self.call("sendMessage", body).await?;
        result["message_id"]
            .as_i64()
            .ok_or_else(|| ApiError::Unanswered("sendMessage: no message id in the answer".into()))
    }

    /// Edit a message the bot sent, dropping its keyboard (an answered or
    /// expired approval's buttons must not stay tappable).
    pub async fn edit_message_text(
        &self,
        chat: i64,
        message_id: i64,
        text: &str,
        html: bool,
    ) -> Result<(), ApiError> {
        let mut body = json!({
            "chat_id": chat,
            "message_id": message_id,
            "text": text,
            "reply_markup": { "inline_keyboard": [] },
        });
        if html {
            body["parse_mode"] = json!("HTML");
        }
        self.call("editMessageText", body).await.map(drop)
    }

    /// Answer a button press; `alert` shows `text` as a popup instead of a
    /// toast. An unanswered answer leaves Telegram's spinner running, which
    /// tells the sender nothing — callers report the server state instead.
    pub async fn answer_callback_query(
        &self,
        callback_id: &str,
        text: Option<&str>,
        alert: bool,
    ) -> Result<(), ApiError> {
        let mut body = json!({ "callback_query_id": callback_id, "show_alert": alert });
        if let Some(text) = text {
            body["text"] = json!(text);
        }
        self.call("answerCallbackQuery", body).await.map(drop)
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value, ApiError> {
        let unanswered =
            |why: String| ApiError::Unanswered(self.redact(format!("{method}: {why}")));
        let response = self
            .http
            .post(format!("{}/{method}", self.base))
            .json(&body)
            .send()
            .await
            .map_err(|error| unanswered(describe(error)))?;
        let status = response.status();
        let answer: Value = response
            .json()
            .await
            .map_err(|_| unanswered(format!("HTTP {status} without an API answer")))?;
        if answer["ok"] == json!(true) {
            return Ok(answer["result"].clone());
        }
        match (
            answer["error_code"].as_i64(),
            answer["description"].as_str(),
        ) {
            (Some(code), Some(description)) => Err(ApiError::Refused {
                code,
                description: self.redact(format!("{method}: {description}")),
                retry_after: answer["parameters"]["retry_after"]
                    .as_u64()
                    .map(Duration::from_secs),
            }),
            _ => Err(unanswered(format!("HTTP {status} without an API answer"))),
        }
    }

    fn redact(&self, text: String) -> String {
        text.replace(&self.token, "<token>")
    }
}

/// One update as Telegram sent it. One that does not read as an update is
/// kept by its id without its message, so it is confirmed and skipped
/// instead of holding up the updates after it (T-0665). Only its id is
/// logged: the rest may be someone's message.
fn read_update(update: Value) -> Option<Update> {
    let update_id = update["update_id"].as_i64();
    serde_json::from_value(update).ok().or_else(|| {
        tracing::warn!(?update_id, "Telegram update unreadable; skipped");
        Some(Update {
            update_id: update_id?,
            message: None,
            callback_query: None,
        })
    })
}

/// What went wrong with a request that got no answer, without its URL.
fn describe(error: reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "could not connect"
    } else {
        "request failed"
    };
    let error = error.without_url();
    let mut why = format!("{kind}: {error}");
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        why.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    why
}

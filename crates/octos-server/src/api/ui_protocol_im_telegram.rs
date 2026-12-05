//! The Telegram transport of `serve.im` (T-0663, `docs/IM_REMOTE_CONTROL.md`
//! §9): a bot's messages in, the bridge's replies out.
//!
//! One loop per bot asks `getUpdates` for what Telegram has not been told
//! is done, gives each message to the bridge, and only then asks from the
//! next offset, which is what tells Telegram. By then the bridge has
//! recorded the message's turn, or answered it. So after a restart, a lost
//! connection, or an update Telegram sends again, the bridge finds the turn
//! that already ran and runs nothing. The offset lives with Telegram, which
//! keeps an update it was not told about for 24 hours; the bridge's time to
//! live refuses anything older than it allows.
//!
//! The loop asks from an offset only right after a batch, to tell Telegram
//! it is done; any other poll, after an empty one or a failure, asks from
//! Telegram's earliest update it was not told about. After a week with no
//! updates Telegram numbers the next one at random, possibly below the last
//! offset, and asking from that offset would confirm it unseen. At worst a
//! batch whose confirmation was lost comes again, and runs nothing again.
//!
//! A reply goes out in pieces Telegram accepts, as HTML when it formats,
//! the first piece as a reply to the message. A send Telegram did not
//! answer may still have arrived, so it is not tried again and the bridge
//! takes the result as not confirmed. Only a send Telegram refused is ever
//! repeated, since a refusal means it did not arrive: once after the wait
//! Telegram asked for, when it refused a result for sending too fast (429),
//! and once as text, when it refused the HTML (T-0665). An answer the bridge
//! gives while it handles a message (a refusal, a command's reply) holds up
//! the messages after it, so its rate limit is not waited out.
//!
//! The loop is the bot's only poller, and nothing stops it but serve: an
//! update that does not read is skipped by `telegram_api`, and a message
//! whose handling panics is logged and skipped after a backoff, in the same
//! task, so the bot is never polled twice (T-0665).

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use octos_bus::coalesce::{ChunkConfig, split_message};
use octos_bus::markdown_html::markdown_to_telegram_html;
use octos_bus::telegram_api::{ApiError, CallbackQuery, Message, TelegramBotApi};

use super::im_bridge::{ImCallback, ImChannel, ImChannelId, ImMessage, ImSender, ServeImBridge};
use super::*;

/// How long one `getUpdates` waits for a message; under the channels' HTTP
/// read timeout.
const WAIT: Duration = Duration::from_secs(25);
/// The wait after a failed `getUpdates`, doubled on each failure in a row.
const BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// The longest wait Telegram may ask for that is waited out before a send
/// is repeated; a poll waits at most this long too.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub(crate) struct TelegramBot {
    id: ImChannelId,
    api: TelegramBotApi,
}

impl TelegramBot {
    pub(crate) fn new(id: ImChannelId, api: TelegramBotApi) -> Self {
        Self { id, api }
    }

    /// Send `text` in pieces; if `patient`, wait out Telegram's rate limit
    /// on a piece.
    async fn deliver(
        &self,
        chat: i64,
        text: &str,
        reply_to: Option<i64>,
        patient: bool,
    ) -> eyre::Result<()> {
        for (index, piece) in split_message(text, &ChunkConfig::telegram())
            .iter()
            .enumerate()
        {
            let reply_to = reply_to.filter(|_| index == 0);
            let html = markdown_to_telegram_html(piece);
            match self.send_piece(chat, &html, true, reply_to, patient).await {
                Err(ApiError::Refused { description, .. })
                    if description.contains("can't parse entities") =>
                {
                    self.send_piece(chat, piece, false, reply_to, patient)
                        .await?
                }
                sent => sent?,
            }
        }
        Ok(())
    }

    /// Send one piece, and, if `patient`, once more after the wait Telegram
    /// asked for if it refused it for sending too fast and the wait is short.
    async fn send_piece(
        &self,
        chat: i64,
        text: &str,
        html: bool,
        reply_to: Option<i64>,
        patient: bool,
    ) -> Result<(), ApiError> {
        match self.api.send_message(chat, text, html, reply_to).await {
            Err(ApiError::Refused {
                retry_after: Some(wait),
                ..
            }) if patient && wait <= MAX_RETRY_AFTER => {
                tokio::time::sleep(wait).await;
                self.api.send_message(chat, text, html, reply_to).await
            }
            sent => sent,
        }
    }
}

#[async_trait::async_trait]
impl ImChannel for TelegramBot {
    fn id(&self) -> ImChannelId {
        self.id.clone()
    }

    fn buttons(&self) -> bool {
        true
    }

    /// Approval buttons are short and plain (no HTML): one row, then the
    /// sent message's id so an answered/expired approval's buttons can be
    /// edited away.
    async fn send_buttons(
        &self,
        chat: i64,
        text: &str,
        reply_to: Option<i64>,
        buttons: &[(String, String)],
    ) -> eyre::Result<Option<i64>> {
        let id = self
            .api
            .send_message_keyboard(chat, text, false, reply_to, &[buttons.to_vec()])
            .await?;
        Ok(Some(id))
    }

    async fn edit(&self, chat: i64, message_id: i64, text: &str) -> eyre::Result<()> {
        self.api
            .edit_message_text(chat, message_id, text, false)
            .await?;
        Ok(())
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
        alert: bool,
    ) -> eyre::Result<()> {
        self.api
            .answer_callback_query(callback_id, Some(text), alert)
            .await?;
        Ok(())
    }

    async fn notify(&self, chat: i64, text: &str) -> octos_store::notification_outbox::SendResult {
        use octos_store::notification_outbox::SendResult;
        match self.api.send_message(chat, text, false, None).await {
            Ok(()) => SendResult::Confirmed,
            Err(ApiError::Refused { .. }) => SendResult::ProviderRefused,
            Err(ApiError::Unanswered(_)) => SendResult::Unconfirmed,
        }
    }

    async fn send(&self, chat: i64, text: &str, reply_to: Option<i64>) -> eyre::Result<()> {
        self.deliver(chat, text, reply_to, true).await
    }

    /// The poller waits on an answer, so a rate limit is not waited out:
    /// the answer is tried once and, refused, dropped (T-0665).
    async fn answer(&self, chat: i64, text: &str, reply_to: Option<i64>) -> eyre::Result<()> {
        self.deliver(chat, text, reply_to, false).await
    }
}

/// The bridge's reading of `message`, as the platform tells it. A message
/// without text has other content (a photo, a file, a sticker, a place, a
/// service note), which the bridge runs none of.
pub(crate) fn im_message(message: &Message) -> ImMessage {
    let sender = match (&message.sender_chat, &message.from) {
        (Some(chat), _) => ImSender::Chat(chat.id),
        (None, Some(user)) if user.is_bot => ImSender::Bot(user.id),
        (None, Some(user)) => ImSender::Person(user.id),
        (None, None) => ImSender::Chat(message.chat.id),
    };
    ImMessage {
        chat: message.chat.id,
        direct: message.chat.kind == "private",
        sender,
        message_id: Some(message.message_id),
        sent_at: DateTime::from_timestamp(message.date, 0),
        text: (message.text.clone())
            .or_else(|| message.caption.clone())
            .unwrap_or_default(),
        attachments: usize::from(message.text.is_none()),
    }
}

/// The bridge's reading of a button press, as the platform tells it. A
/// press without its callback id cannot be ACKed and without data cannot
/// name an approval: it is not the bridge's to answer.
pub(crate) fn im_callback(query: &CallbackQuery) -> Option<ImCallback> {
    let message = query.message.as_ref()?;
    if message.chat.kind != "private" {
        return None;
    }
    let sender = match &query.from {
        Some(user) if user.is_bot => ImSender::Bot(user.id),
        Some(user) => ImSender::Person(user.id),
        None => return None,
    };
    Some(ImCallback {
        chat: message.chat.id,
        sender,
        callback_id: query.id.clone(),
        data: query.data.clone()?,
    })
}

/// The stable `im/status/get` code for a poll failure (UPCR-2026-R0181A057):
/// never the raw API text.
fn im_poll_error_code(error: &ApiError) -> &'static str {
    match error {
        ApiError::Refused { code, .. } if *code == 401 || *code == 403 => "auth_failed",
        ApiError::Refused { code, .. } if *code == 429 => "rate_limited",
        _ => "poll_unreachable",
    }
}

/// Give `bot`'s messages to `bridge` until aborted.
pub(crate) async fn poll(
    bridge: Arc<ServeImBridge>,
    bot: Arc<TelegramBot>,
    status: super::im_status::ImStatusRegistry,
    ledger: Arc<UiProtocolLedger>,
) {
    poll_with(
        &bot,
        &status,
        &ledger,
        {
            let bridge = bridge.clone();
            move |message| {
                let bridge = bridge.clone();
                // A turn this starts runs on and replies by itself.
                async move { drop(bridge.handle(message).await) }
            }
        },
        move |callback| {
            let bridge = bridge.clone();
            async move { bridge.handle_callback(callback).await }
        },
    )
    .await
}

/// Give `bot`'s messages to `handle` and its button presses to
/// `handle_callback` until aborted.
pub(crate) async fn poll_with<F, Fut, G, Gut>(
    bot: &TelegramBot,
    status: &super::im_status::ImStatusRegistry,
    ledger: &UiProtocolLedger,
    handle: F,
    handle_callback: G,
) where
    F: Fn(ImMessage) -> Fut,
    Fut: Future<Output = ()>,
    G: Fn(ImCallback) -> Gut,
    Gut: Future<Output = ()>,
{
    // After the last batch, the offset that confirms it; else 0.
    let mut offset = 0;
    let mut backoff = BACKOFF;
    let identity = tokio::sync::OnceCell::new();
    loop {
        let asked = std::mem::take(&mut offset);
        let updates = match bot.api.get_updates(asked, WAIT).await {
            Ok(updates) => {
                status.poll_ok(&bot.id);
                updates
            }
            Err(error) => {
                status.transport_error(&bot.id, im_poll_error_code(&error));
                warn!(bot = bot.id.bot, %error, "serve.im: Telegram getUpdates failed; asking again");
                let wait = match &error {
                    ApiError::Refused {
                        retry_after: Some(wait),
                        ..
                    } => (*wait).min(MAX_RETRY_AFTER),
                    _ => backoff,
                };
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        backoff = BACKOFF;
        for update in updates {
            if let Some(query) = &update.callback_query {
                let Some(callback) = im_callback(query) else {
                    if let Err(error) = bot
                        .answer_callback(
                            &query.id,
                            "This approval button is not available here.",
                            true,
                        )
                        .await
                    {
                        warn!(bot = bot.id.bot, %error, "serve.im: Telegram callback refusal was not confirmed");
                    }
                    offset = offset.max(update.update_id + 1);
                    continue;
                };
                let handled = AssertUnwindSafe(async { handle_callback(callback).await });
                if handled.catch_unwind().await.is_err() {
                    tracing::error!(
                        bot = bot.id.bot,
                        update_id = update.update_id,
                        "serve.im: handling a Telegram callback panicked; skipped it"
                    );
                }
            }
            if let Some(message) = &update.message {
                let handled = AssertUnwindSafe(async {
                    match message.chat.kind.as_str() {
                        "group" | "supergroup" => {
                            let Ok(me) = identity.get_or_try_init(|| bot.api.get_me()).await else {
                                return;
                            };
                            let Some(message) =
                                message.group_mention(me).filter(|_| me.id == bot.id.bot)
                            else {
                                return;
                            };
                            let installation = octos_store::im_group_bindings::Installation {
                                platform: octos_store::im_group_bindings::Platform::Telegram,
                                bot: bot.id.bot.to_string(),
                                tenant: None,
                            };
                            if let Err(error) =
                                super::group_bindings::handle_pairing(ledger, installation, message)
                                    .await
                            {
                                tracing::error!(%error, "Telegram group pairing storage unavailable");
                            }
                        }
                        "private" => handle(im_message(message)).await,
                        _ => {}
                    }
                });
                if handled.catch_unwind().await.is_err() {
                    tracing::error!(
                        bot = bot.id.bot,
                        update_id = update.update_id,
                        chat = message.chat.id,
                        "serve.im: handling a Telegram message panicked; skipped it"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
            offset = offset.max(update.update_id + 1);
        }
    }
}

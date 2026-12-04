//! Notification-only consumer of an authenticated WeCom bot connection.
use super::external_turns::BoundChat;
use super::im_bridge::ImBinding;
use crate::api::notification_events::PrivateRecipient;
use octos_bus::{Channel, WeComBotChannel, wecom_bot_channel::WeComSendOutcome};
use octos_store::notification_outbox::SendResult;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

pub(super) struct Bot {
    channel: Arc<WeComBotChannel>,
    private: Arc<Mutex<HashSet<String>>>,
}

impl Bot {
    pub fn new(id: &str, secret: &str, allowed: &[String]) -> Self {
        Self {
            channel: Arc::new(WeComBotChannel::new(
                id,
                secret,
                allowed.to_vec(),
                Arc::new(AtomicBool::new(false)),
            )),
            private: Default::default(),
        }
    }

    pub fn recipient(&self, binding: &ImBinding<String>) -> Arc<dyn PrivateRecipient> {
        Arc::new(Recipient {
            user: binding.sender.clone(),
            target: binding.target.clone(),
            private: self.private.clone(),
            channel: self.channel.clone(),
        })
    }

    pub fn start(self) -> [tokio::task::JoinHandle<()>; 2] {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let reader = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                let message: octos_core::InboundMessage = message;
                if message.chat_id == message.sender_id
                    && message
                        .metadata
                        .pointer("/wecom_bot/private")
                        .and_then(|v| v.as_bool())
                        == Some(true)
                {
                    self.private
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(message.sender_id);
                }
            }
        });
        let channel = tokio::spawn(async move {
            if let Err(error) = self.channel.start(tx).await {
                tracing::error!(%error,"WeCom notification socket stopped");
            }
        });
        [reader, channel]
    }
}

struct Recipient {
    user: String,
    target: BoundChat,
    private: Arc<Mutex<HashSet<String>>>,
    channel: Arc<WeComBotChannel>,
}

#[async_trait::async_trait]
impl PrivateRecipient for Recipient {
    fn available(&self) -> bool {
        self.private
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&self.user)
            && self.target.is_current().unwrap_or(false)
    }
    async fn send(&self, text: &str) -> SendResult {
        if !self.available() {
            return SendResult::Disconnected;
        }
        match self.channel.send_confirmed(&self.user, text).await {
            WeComSendOutcome::Confirmed => SendResult::Confirmed,
            WeComSendOutcome::Rejected(_) => SendResult::ProviderRefused,
            WeComSendOutcome::Disconnected => SendResult::Disconnected,
            WeComSendOutcome::Unconfirmed => SendResult::Unconfirmed,
        }
    }
}

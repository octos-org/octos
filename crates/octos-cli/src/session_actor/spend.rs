//! Attribute gateway model calls to their profile and channel session.
use super::{SessionActor, inbound_client_message_id, text_outbound};
use crate::{
    config::{Config, ModelSpendConfig},
    usage_ledger::PersistentUsageLedger,
    user_store::UserStore,
};
use eyre::WrapErr;
use octos_core::{InboundMessage, METADATA_SENDER_USER_ID, OutboundMessage};
use std::{path::Path, sync::Arc};
use tokio::sync::mpsc;

pub struct GatewaySpend {
    limits: ModelSpendConfig,
    outbound: mpsc::Sender<OutboundMessage>,
    users: Arc<UserStore>,
    connect_timeout: u64,
}

impl GatewaySpend {
    pub async fn from_config(
        config: &Config,
        profile: &str,
        db: &PersistentUsageLedger,
        home: &Path,
        outbound: mpsc::Sender<OutboundMessage>,
    ) -> eyre::Result<Option<Arc<Self>>> {
        let Some(limits) = &config.spend_limits else {
            return Ok(None);
        };
        let (daily, session) = (limits.daily_microusd, limits.per_session_microusd);
        let (db, id) = (db.clone(), profile.to_owned());
        tokio::task::spawn_blocking(move || db.configure_profile_spend(&id, daily, session))
            .await??;
        if !limits.capped() {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self {
            limits: limits.clone(),
            outbound,
            users: Arc::new(UserStore::open(home)?),
            connect_timeout: config
                .gateway
                .as_ref()
                .and_then(|g| g.llm_connect_timeout_secs)
                .unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
        })))
    }
}

impl SessionActor {
    pub(super) fn spend_for_turn(
        &self,
        inbound: &InboundMessage,
    ) -> Option<(Arc<crate::runtime::model_spend::TurnSpend>, u64)> {
        let spend = self.spend.as_ref()?;
        let thread = inbound_client_message_id(inbound);
        // Shared channels get a pointer to the owner's private approval, even
        // when the actor would normally buffer replies for an inactive topic.
        let notice = text_outbound(
            &self.channel,
            &self.chat_id,
            "This turn is paused. Sign in to Octos as the profile owner and open this gateway conversation to review the pending approval. Approving continues the same turn.",
            inbound.message_id.clone(),
            serde_json::json!({
                "thread_id": thread,
                "topic": self.session_key.topic(),
                METADATA_SENDER_USER_ID: self.sender_user_id,
            }),
        );
        let outbound = spend.outbound.clone();
        let turn = thread
            .and_then(|id| uuid::Uuid::parse_str(&id).ok())
            .map(octos_core::ui_protocol::TurnId)
            .unwrap_or_default();
        let billing = crate::runtime::model_spend::for_turn(
            &spend.limits,
            &self.usage_profile_id,
            &self.data_dir,
            self.session_key.clone(),
            turn,
            Some(spend.users.clone()),
            move |_| {
                let (outbound, notice) = (outbound.clone(), notice.clone());
                async move {
                    outbound
                        .send(notice)
                        .await
                        .wrap_err("Sending the gateway approval notice")
                }
            },
        );
        Some((billing, spend.connect_timeout))
    }
}

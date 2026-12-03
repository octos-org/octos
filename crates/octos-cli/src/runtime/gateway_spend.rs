//! Attribute gateway model calls to their profile and channel session.
use crate::{
    config::{Config, ModelSpendConfig},
    usage_ledger::PersistentUsageLedger,
    user_store::UserStore,
};
use octos_core::OutboundMessage;
use std::{path::Path, sync::Arc};
use tokio::sync::mpsc;

pub struct GatewaySpend {
    pub(crate) limits: ModelSpendConfig,
    pub(crate) outbound: mpsc::Sender<OutboundMessage>,
    pub(crate) users: Arc<UserStore>,
    pub(crate) connect_timeout: u64,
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

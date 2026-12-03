//! Attribute gateway model calls to their profile and channel session.
use super::model_spend;
use crate::{
    config::{Config, ModelSpendConfig},
    usage_ledger::PersistentUsageLedger,
    user_store::UserStore,
};
use octos_core::{SessionKey, ui_protocol::TurnId};
use std::{path::Path, sync::Arc};

pub struct GatewaySpend {
    limits: ModelSpendConfig,
    users: Arc<UserStore>,
    connect_timeout: u64,
}

impl GatewaySpend {
    pub async fn from_config(
        config: &Config,
        profile: &str,
        db: &PersistentUsageLedger,
        home: &Path,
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
            users: Arc::new(UserStore::open(home)?),
            connect_timeout: config
                .gateway
                .as_ref()
                .and_then(|g| g.llm_connect_timeout_secs)
                .unwrap_or(octos_llm::DEFAULT_LLM_CONNECT_TIMEOUT_SECS),
        })))
    }

    pub fn turn(
        &self,
        profile: &str,
        dir: &Path,
        session: &SessionKey,
        message: Option<&str>,
    ) -> (Arc<model_spend::TurnSpend>, u64) {
        let turn = message
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(TurnId)
            .unwrap_or_default();
        (
            model_spend::for_turn(
                &self.limits,
                profile,
                dir,
                session.clone(),
                turn,
                Some(self.users.clone()),
                |_| Ok(()),
            ),
            self.connect_timeout,
        )
    }
}

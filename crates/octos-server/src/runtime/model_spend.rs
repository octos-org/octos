//! Profile accounting for a physical Chat Completions send.
use crate::{
    config::{ConfiguredModelPrice, ModelSpendConfig},
    user_store::{UserRole, UserStore},
};
use eyre::{Result, ensure, eyre};
use octos_core::SessionKey;
use octos_llm::{openai::OpenAiBilling, pricing::ModelPricing};
use octos_store::usage_ledger::{
    PersistentUsageLedger,
    spend::{SpendAdmission, SpendApproval, SpendOrigin, SpendQuote},
};
use octos_ui_protocol::ui_protocol::TurnId;
use serde_json::Value;
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub static DECISIONS: std::sync::LazyLock<tokio::sync::watch::Sender<()>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(()).0);

type Announcement = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

pub fn for_turn<F>(
    limits: &ModelSpendConfig,
    profile: &str,
    data_dir: &Path,
    session: SessionKey,
    turn: TurnId,
    users: Option<Arc<UserStore>>,
    announce: impl Fn(SpendApproval) -> F + Send + Sync + 'static,
) -> Arc<TurnSpend>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    Arc::new(TurnSpend {
        profile: profile.to_string(),
        dir: data_dir.to_owned(),
        prices: limits.model_pricing.clone(),
        session,
        turn,
        users,
        announce: Box::new(move |approval| Box::pin(announce(approval))),
        denied: AtomicBool::new(false),
        waiting: tokio::sync::watch::channel(0).0,
    })
}

pub struct TurnSpend {
    profile: String,
    dir: PathBuf,
    prices: std::collections::HashMap<String, ConfiguredModelPrice>,
    session: SessionKey,
    turn: TurnId,
    users: Option<Arc<UserStore>>,
    announce: Box<dyn Fn(SpendApproval) -> Announcement + Send + Sync>,
    denied: AtomicBool,
    waiting: tokio::sync::watch::Sender<usize>,
}

impl TurnSpend {
    /// Waiting for the account owner consumes no time from the gateway's model deadline.
    pub async fn with_timeout<T>(
        self: Arc<Self>,
        connect_timeout: u64,
        timeout: std::time::Duration,
        future: impl std::future::Future<Output = T>,
    ) -> std::result::Result<T, tokio::time::error::Elapsed> {
        let mut waiting = self.waiting.subscribe();
        let run = octos_llm::openai::with_turn_billing(Some(self), connect_timeout, future);
        tokio::pin!(run);
        let mut remaining = timeout;
        loop {
            let paused = *waiting.borrow_and_update() != 0;
            if paused {
                tokio::select! {
                    value = &mut run => return Ok(value),
                    _ = waiting.changed() => {}
                }
            } else {
                let start = tokio::time::Instant::now();
                tokio::select! {
                    value = tokio::time::timeout(remaining, &mut run) => return value,
                    _ = waiting.changed() => remaining = remaining.saturating_sub(start.elapsed()),
                }
            }
        }
    }
}

// Freeze both prices with the attempt. Settlement cannot pick up a later tariff.
#[derive(serde::Serialize, serde::Deserialize)]
struct PricedAttempt {
    id: String,
    input: u64,
    output: u64,
}

impl PricedAttempt {
    fn new(rates: ModelPricing) -> Result<Self> {
        // Convert USD per million to micro-USD per million before multiplication.
        fn rate(price: f64) -> Result<u64> {
            let units = (price * 1_000_000.).round();
            ensure!(
                units.is_finite()
                    && (0.0..=((1u64 << 53) - 1) as f64).contains(&units)
                    && units / 1_000_000. == price,
                "Configure nonnegative model prices with up to six decimal places"
            );
            Ok(units as u64)
        }
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            input: rate(rates.input_per_million)?,
            output: rate(rates.output_per_million)?,
        })
    }

    fn cost(&self, input: u64, output: u64) -> Result<u64> {
        let total = u128::from(input) * u128::from(self.input)
            + u128::from(output) * u128::from(self.output);
        Ok(total.div_ceil(1_000_000).try_into()?)
    }
}

// The blocking writer can outlive the turn that is awaiting admission.
// Only the live sender can take the attempt ID and proceed to HTTP.
struct UnsentReservation {
    db: PersistentUsageLedger,
    profile: String,
    id: Option<String>,
}

impl Drop for UnsentReservation {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let (db, profile) = (self.db.clone(), self.profile.clone());
            tokio::task::spawn_blocking(move || {
                if let Err(error) = db.settle_priced_attempt(&profile, &id, 0) {
                    tracing::error!(%error, "could not release unsent model reservation");
                }
            });
        }
    }
}

struct PendingAttempt {
    waiting: tokio::sync::watch::Sender<usize>,
    dir: PathBuf,
    profile: String,
    session: String,
    id: String,
}
impl Drop for PendingAttempt {
    fn drop(&mut self) {
        self.waiting.send_modify(|count| *count -= 1);
        let (dir, profile, session, id) = (
            self.dir.clone(),
            self.profile.clone(),
            self.session.clone(),
            self.id.clone(),
        );
        tokio::task::spawn_blocking(move || {
            if let Err(error) = PersistentUsageLedger::open_sync(dir)
                .and_then(|db| db.cancel_pending_spend(&profile, &session, &id))
            {
                tracing::warn!(%error, "could not cancel pending spend approval");
            }
        });
    }
}

#[async_trait::async_trait]
impl OpenAiBilling for TurnSpend {
    fn origin(&self) -> Option<(&str, &str)> {
        Some((&self.profile, &self.session.0))
    }

    async fn reserve(&self, endpoint: &reqwest::Url, body: &[u8]) -> Result<String> {
        ensure!(
            !self.denied.load(Ordering::Acquire),
            "Spending denied for this turn"
        );
        let mut request: serde_json::Map<String, Value> = serde_json::from_slice(body)?;
        let model = request
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| eyre!("Missing request model"))?
            .to_string();
        let rates = self.prices.get(&model).and_then(ConfiguredModelPrice::rates).ok_or_else(|| eyre!(
            "Spend limit active: ask the administrator to configure input and output prices for {model} under spend_limits.model_pricing"
        ))?;
        let attempt = PricedAttempt::new(rates)?;
        let max_output = request
            .get("max_completion_tokens")
            .and_then(Value::as_u64)
            .or_else(|| request.get("max_tokens").and_then(Value::as_u64))
            .ok_or_else(|| eyre!("Missing output limit for priced model request"))?;
        // One token per serialized UTF-8 byte conservatively counts text, framing
        // and tool schemas without assuming a vendor tokenizer or sending input.
        let messages = request
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| eyre!("Missing messages"))?;
        ensure!(
            !messages
                .iter()
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .any(|p| p["type"] != "text"),
            "Spend limit active: cannot count non-text model inputs locally"
        );
        request.retain(|key, _| {
            matches!(
                key.as_str(),
                "messages" | "tools" | "tool_choice" | "response_format"
            )
        });
        let input_allowance = serde_json::to_vec(&request)?.len().try_into()?;
        let maximum = attempt.cost(input_allowance, max_output)?;
        let quote = SpendQuote {
            checkpoint: attempt.id.clone(),
            route: endpoint.origin().ascii_serialization(),
            model,
            tariff: format!("{}/{}", attempt.input, attempt.output),
            maximum_microusd: maximum,
        };
        let mut decisions = DECISIONS.subscribe();
        let mut cancellation = None;
        let mut shown = None;
        loop {
            let (dir, profile, session, turn, quote, users) = (
                self.dir.clone(),
                self.profile.clone(),
                self.session.0.clone(),
                self.turn.clone(),
                quote.clone(),
                self.users.clone(),
            );
            let prior = cancellation.take();
            let waiting = self.waiting.clone();
            let (admission, pending, mut unsent) = tokio::task::spawn_blocking(move || {
                let db = PersistentUsageLedger::open_sync(&dir)?;
                let id = quote.checkpoint.clone();
                let admission = db.admit_attributed_spend(
                    SpendOrigin {
                        profile: &profile,
                        session: &session,
                        job: None,
                        turn_id: Some(&turn),
                    },
                    &id,
                    quote,
                    |actor| {
                        if actor == "admin" {
                            return Ok(true);
                        }
                        let (id, generation): (String, chrono::DateTime<chrono::Utc>) =
                            serde_json::from_str(actor)?;
                        let Some(store) = &users else {
                            return Ok(false);
                        };
                        Ok(store.get(&id)?.is_some_and(|user| {
                            user.created_at == generation
                                && (id == profile || user.role == UserRole::Admin)
                        }))
                    },
                )?;
                let unsent =
                    matches!(admission, SpendAdmission::Reserved).then(|| UnsentReservation {
                        db,
                        profile: profile.clone(),
                        id: Some(id.clone()),
                    });
                let pending = match admission {
                    SpendAdmission::Pending(_) => Some(prior.unwrap_or_else(|| {
                        waiting.send_modify(|count| *count += 1);
                        PendingAttempt {
                            waiting,
                            dir,
                            profile,
                            session,
                            id,
                        }
                    })),
                    _ => None,
                };
                Ok::<_, eyre::Report>((admission, pending, unsent))
            })
            .await??;
            cancellation = pending;
            match admission {
                SpendAdmission::Reserved => {
                    let receipt = serde_json::to_string(&attempt)?;
                    unsent.as_mut().expect("reserved attempt").id.take();
                    return Ok(receipt);
                }
                SpendAdmission::Denied => {
                    self.denied.store(true, Ordering::Release);
                    eyre::bail!("Spending denied for this turn");
                }
                SpendAdmission::AlreadyRecorded => {
                    eyre::bail!("Model attempt was already dispatched")
                }
                SpendAdmission::Pending(approval) => {
                    if shown.as_ref() != Some(&approval.id) {
                        shown = Some(approval.id.clone());
                        (self.announce)(*approval).await?;
                    }
                    // Serve can record the decision from a different process.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        decisions.changed(),
                    )
                    .await;
                }
            }
        }
    }

    async fn settle(&self, attempt: &str, usage: &Value) -> Result<()> {
        let (Some(input), Some(output)) = (
            usage["prompt_tokens"].as_u64(),
            usage["completion_tokens"].as_u64(),
        ) else {
            return Ok(());
        };
        let attempt: PricedAttempt = serde_json::from_str(attempt)?;
        let cost = attempt.cost(input, output)?;
        let (profile, dir) = (self.profile.clone(), self.dir.clone());
        tokio::task::spawn_blocking(move || {
            PersistentUsageLedger::open_sync(dir)?.settle_priced_attempt(
                &profile,
                &attempt.id,
                cost,
            )
        })
        .await?
    }
}

pub async fn run_with_timeout<T>(
    billing: Option<(Arc<TurnSpend>, u64)>,
    deadline: std::time::Duration,
    future: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    match billing {
        Some((turn, connect_timeout)) => turn.with_timeout(connect_timeout, deadline, future).await,
        None => tokio::time::timeout(deadline, future).await,
    }
}

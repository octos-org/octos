//! `serve.im` (T-0654, `docs/IM_REMOTE_CONTROL.md` §7, §11): the bridges a
//! serve's config asks for, made before serve starts a gateway or takes a
//! request.
//!
//! Each entry is one bot. Serve takes the bot first (its owner lock, by the
//! bot's id), so no gateway, of this serve or of another, consumes it too.
//! Then every binding must name an existing chat of a profile this serve
//! serves, and the bridge must accept the whole entry. Anything wrong stops
//! serve with a message that names the entry: no default profile, no
//! allow-all, no partial start. The config is read once, so a binding
//! removed from it, a revocation included, is gone from the next start on.
//!
//! Once every entry is valid, Telegram starts polling and Feishu starts
//! accepting verified callbacks on its dedicated loopback listener.

use std::collections::HashSet;

use octos_bus::telegram_api::{self, TelegramBotApi};

use crate::bot_owner::{self, BotOwner, HANDOFF};
use crate::config::{ServeImBinding, ServeImChannel};

use super::external_turns::{BoundChat, BoundProfile, ExternalTurns};
use super::im_bridge::{ImBinding, ImChannel, ImChannelId, PlatformId, ServeImBridge};
use super::im_feishu::{self, FeishuBot};
use super::im_telegram::{TelegramBot, poll};
use super::*;

/// What `serve.im` made, kept while serve runs.
pub struct ServeIm {
    wecom: Vec<super::im_wecom::Bot>,
    pub(crate) bridges: Vec<Arc<ServeImBridge>>,
    group_turns: Arc<ExternalTurns>,
    pub(super) callbacks: Vec<(tokio::net::TcpListener, axum::Router, ImChannelId<String>)>,
    pollers: Vec<tokio::task::JoinHandle<()>>,
    shutdown: tokio_util::sync::CancellationToken,
    _owners: Vec<BotOwner>,
    notification_bindings: Vec<crate::api::notification_events::DestinationBinding>,
}

impl ServeIm {
    pub(super) async fn activate_notifications(
        &mut self,
        state: &Arc<AppState>,
        web_url: Option<&str>,
    ) -> eyre::Result<()> {
        if !self.notification_bindings.is_empty() {
            let ledger = event_ledger(state).await;
            let events = ledger.notifications.clone();
            if let Some(url) = web_url {
                events.set_web_url(url)?;
            }
            for target in self.notification_bindings.drain(..) {
                events.register(target)?;
            }
            let state = state.clone();
            let shutdown = self.shutdown.clone();
            self.pollers.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = shutdown.cancelled() => break,
                        _ = tick.tick() => {
                            if let Err(error) = events.deliver_queued(&state, &ledger).await {
                                tracing::error!(%error, "notification dispatch failed");
                            }
                        }
                    }
                }
            }));
        }
        Ok(())
    }
    pub(super) fn listen_feishu(&mut self, status: &super::im_status::ImStatusRegistry) {
        for (listener, router, id) in self.callbacks.drain(..) {
            let status = status.clone();
            let shutdown = self.shutdown.clone();
            tokio::spawn(async move {
                if let Err(error) = axum::serve(listener, router)
                    .with_graceful_shutdown(shutdown.cancelled_owned())
                    .await
                {
                    status.transport_error(&id, "callback_stopped");
                    tracing::error!(%error, "serve.im: Feishu callback listener stopped");
                }
            });
        }
    }
}

impl Drop for ServeIm {
    /// No bot is polled once its lock may go.
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.pollers.iter().for_each(|poller| poller.abort());
    }
}

/// `serve.im` for this serve: tokens from its environment, locks in this
/// user's directory, and Telegram's own Bot API.
pub async fn start_serve_im(
    state: &Arc<AppState>,
    entries: &[ServeImChannel],
    data_dir: &Path,
    web_url: Option<&str>,
) -> eyre::Result<ServeIm> {
    let dir = bot_owner::default_dir()
        .ok_or_else(|| eyre::eyre!("serve.im: no home directory to keep bot locks in"))?;
    let holder = format!("octos serve, data dir {}", data_dir.display());
    let env = |name: &str| std::env::var(name).ok();
    let mut im = start(
        state,
        entries,
        env,
        &dir,
        &holder,
        telegram_api::API,
        im_feishu::API,
    )
    .await
    .map_err(|why| eyre::eyre!(why))?;
    im.activate_notifications(state, web_url).await?;
    info!(bots = entries.len(), "serve.im: listening for bound chats");
    Ok(im)
}

/// Start bot transports only after all owners, bindings and callback ports are ready.
pub(crate) async fn start(
    state: &Arc<AppState>,
    entries: &[ServeImChannel],
    env: impl Fn(&str) -> Option<String>,
    owners_dir: &Path,
    holder: &str,
    api: &str,
    feishu_api: &str,
) -> Result<ServeIm, String> {
    let bots = StdMutex::new(Vec::new());
    let channel = |id, token: &str| {
        let bot = Arc::new(TelegramBot::new(id, TelegramBotApi::new(api, token)));
        bots.lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(bot.clone());
        bot as Arc<dyn ImChannel>
    };
    let mut im = assemble(state, entries, env, owners_dir, holder, channel, feishu_api).await?;
    let bots = bots.into_inner().unwrap_or_else(|p| p.into_inner());
    let polled = im.bridges.iter().cloned().zip(bots);
    let status = state.im_status.clone();
    let mut pollers: Vec<tokio::task::JoinHandle<()>> = polled
        .map(|(bridge, bot)| {
            tokio::spawn(poll(bridge, bot, status.clone(), im.group_turns.clone()))
        })
        .collect();
    // Projected approvals outlive their buttons: sweep them past the TTL so
    // the original message is marked expired even without a press.
    pollers.extend(im.bridges.iter().cloned().map(|bridge| {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                bridge.expire_stale_buttons(chrono::Utc::now()).await;
            }
        })
    }));
    for bot in im.wecom.drain(..) {
        pollers.extend(bot.start());
    }
    im.pollers = pollers;
    im.listen_feishu(&status);
    Ok(im)
}

/// Make `entries`' bridges: each bot's token read through `env`, its lock
/// taken in `owners_dir` for `holder`, its replies sent through the
/// `channel` made from its id and token.
pub(crate) async fn assemble(
    state: &Arc<AppState>,
    entries: &[ServeImChannel],
    env: impl Fn(&str) -> Option<String>,
    owners_dir: &Path,
    holder: &str,
    channel: impl Fn(ImChannelId, &str) -> Arc<dyn ImChannel>,
    feishu_api: &str,
) -> Result<ServeIm, String> {
    let ledger = event_ledger(state).await;
    let mut im = ServeIm {
        wecom: Vec::new(),
        bridges: Vec::new(),
        group_turns: Arc::new(ExternalTurns::new(
            state.clone(),
            ledger.clone(),
            contract_stores(),
        )),
        callbacks: Vec::new(),
        pollers: Vec::new(),
        shutdown: Default::default(),
        _owners: Vec::new(),
        notification_bindings: Vec::new(),
    };
    let mut bots = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let refuse = |why: String| format!("serve.im[{index}]: {why}");
        let secret = |name: &str| {
            env(name)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| refuse(format!("{name} is not set")))
        };
        let contracts = state.server_runtime().contracts.clone();
        let turns = ExternalTurns::new(state.clone(), ledger.clone(), contracts);
        match entry {
            ServeImChannel::Telegram {
                token_env,
                allowed_senders,
                ttl_secs,
                bindings,
            } => {
                let token = secret(token_env)?;
                let bot = bot_owner::telegram_bot_id(&token).ok_or_else(|| {
                    refuse(format!("{token_env} does not hold a Telegram bot token"))
                })?;
                let id = ImChannelId {
                    platform: "telegram".into(),
                    bot,
                };
                if !bots.insert((id.platform.clone(), bot.to_string())) {
                    return Err(refuse(format!("telegram bot {bot} is listed twice")));
                }
                im._owners.push(
                    BotOwner::claim(owners_dir, "telegram", bot, holder, HANDOFF)
                        .map_err(refuse)?,
                );
                let transport = channel(id, &token);
                let configured = bindings;
                let bindings = bound_chats(state, &transport.id(), bindings)
                    .await
                    .map_err(refuse)?;
                let bridge = ServeImBridge::new(
                    turns,
                    transport,
                    allowed_senders.clone(),
                    bindings,
                    Duration::from_secs(*ttl_secs),
                    state.im_status.clone(),
                )
                .map_err(refuse)?;
                register_notifications(
                    state,
                    &ledger,
                    &bridge,
                    configured,
                    *ttl_secs,
                    &mut im.notification_bindings,
                )
                .map_err(refuse)?;
                im.bridges.push(bridge);
            }
            ServeImChannel::Wecom {
                bot_id,
                secret_env,
                allowed_senders,
                ttl_secs,
                bindings,
            } => {
                if !bots.insert(("wecom".into(), bot_id.clone())) {
                    return Err(refuse("duplicate WeCom bot".into()));
                }
                if allowed_senders.is_empty() || *ttl_secs == 0 || *ttl_secs > 86400 {
                    return Err(refuse("WeCom notifications require allowed senders and a TTL from 1 to 86400 seconds".into()));
                }
                let credential = secret(secret_env)?;
                im._owners
                    .push(BotOwner::claim_wecom(owners_dir, bot_id, holder).map_err(refuse)?);
                let id = ImChannelId {
                    platform: "wecom".into(),
                    bot: bot_id.clone(),
                };
                let bound = bound_chats(state, &id, bindings).await.map_err(refuse)?;
                let bot = super::im_wecom::Bot::new(bot_id, &credential, allowed_senders);
                let mut chats = HashSet::new();
                for (binding, target) in bindings.iter().zip(bound) {
                    if binding.notification_owner.is_none()
                        || binding.chat.trim().is_empty()
                        || binding.chat != binding.sender
                        || !allowed_senders.contains(&binding.sender)
                        || !chats.insert(&binding.chat)
                    {
                        return Err(refuse("WeCom requires a unique private user chat, an allowed sender and an explicit notification owner".into()));
                    }
                    let recipient = bot.recipient(&target);
                    register_notification(
                        state,
                        &ledger,
                        binding,
                        &target,
                        *ttl_secs,
                        recipient,
                        &mut im.notification_bindings,
                    )
                    .map_err(refuse)?;
                }
                im.wecom.push(bot);
            }
            ServeImChannel::Feishu {
                app_id,
                app_secret_env,
                encrypt_key_env,
                verification_token_env,
                webhook_port,
                allowed_senders,
                ttl_secs,
                bindings,
            } => {
                if !bots.insert(("feishu".into(), app_id.clone())) {
                    return Err(refuse(format!("feishu bot {app_id} is listed twice")));
                }
                let app_secret = secret(app_secret_env)?;
                let key = secret(encrypt_key_env)?;
                let token = secret(verification_token_env)?;
                if allowed_senders
                    .iter()
                    .any(|id| !im_feishu::valid_id(id, "ou_"))
                    || bindings.iter().any(|b| {
                        !im_feishu::valid_id(&b.chat, "oc_")
                            || !im_feishu::valid_id(&b.sender, "ou_")
                    })
                {
                    return Err(refuse(
                        "Feishu bindings require an oc_ chat id and an ou_ sender open id".into(),
                    ));
                }
                im._owners
                    .push(BotOwner::claim_feishu(owners_dir, app_id, holder).map_err(refuse)?);
                let id = ImChannelId {
                    platform: "feishu".into(),
                    bot: app_id.clone(),
                };
                let configured = bindings;
                let bindings = bound_chats(state, &id, bindings).await.map_err(refuse)?;
                let bot = Arc::new(FeishuBot {
                    id: id.clone(),
                    shutdown: im.shutdown.clone(),
                    api: octos_bus::FeishuChannel::serve_bot(app_id, &app_secret, feishu_api),
                });
                let bridge = ServeImBridge::new(
                    turns,
                    bot.clone(),
                    allowed_senders.clone(),
                    bindings,
                    Duration::from_secs(*ttl_secs),
                    state.im_status.clone(),
                )
                .map_err(refuse)?;
                register_notifications(
                    state,
                    &ledger,
                    &bridge,
                    configured,
                    *ttl_secs,
                    &mut im.notification_bindings,
                )
                .map_err(refuse)?;
                let listener =
                    tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, *webhook_port))
                        .await
                        .map_err(|e| refuse(format!("Feishu callback port {webhook_port}: {e}")))?;
                im.callbacks.push((
                    listener,
                    im_feishu::router(bot, key, token, bridge, im.group_turns.clone()),
                    id,
                ));
            }
        }
    }
    Ok(im)
}

fn register_notifications<I: PlatformId>(
    state: &AppState,
    ledger: &UiProtocolLedger,
    bridge: &Arc<ServeImBridge<I>>,
    configured: &[ServeImBinding<I>],
    ttl: u64,
    targets: &mut Vec<crate::api::notification_events::DestinationBinding>,
) -> Result<(), String> {
    for binding in configured.iter().filter(|b| b.notification_owner.is_some()) {
        let bound = bridge
            .binding(binding.chat.clone())
            .ok_or("notification chat has no active binding")?;
        let recipient = Arc::new(super::im_bridge::BoundRecipient {
            bridge: Arc::downgrade(bridge),
            chat: binding.chat.clone(),
        });
        register_notification(state, ledger, binding, &bound, ttl, recipient, targets)?;
    }
    Ok(())
}

fn register_notification<I: PlatformId>(
    state: &AppState,
    ledger: &UiProtocolLedger,
    binding: &ServeImBinding<I>,
    bound: &ImBinding<I>,
    ttl: u64,
    recipient: Arc<dyn crate::api::notification_events::PrivateRecipient>,
    targets: &mut Vec<crate::api::notification_events::DestinationBinding>,
) -> Result<(), String> {
    use crate::api::notification_events::{DestinationBinding, owner_key};
    use crate::config::ServeNotificationOwner;
    let owner = binding
        .notification_owner
        .as_ref()
        .ok_or("missing notification owner")?;
    let user = state
        .user_store
        .as_ref()
        .map(|s| s.get(&binding.profile))
        .transpose()
        .map_err(|_| "cannot read binding owner")?
        .flatten();
    let matched = match owner {
        ServeNotificationOwner::LocalAdmin => user.is_none(),
        ServeNotificationOwner::User(id) => user.is_some_and(|u| u.id == *id),
    };
    if !matched {
        return Err("notification owner does not own the bound profile".into());
    }
    let owner_key = owner_key(state, &binding.profile).map_err(|e| e.to_string())?;
    let binding_key = serde_json::to_string(&(
        &owner_key,
        &bound.channel.platform,
        bound.channel.bot.to_string(),
        binding.chat.to_string(),
        binding.sender.to_string(),
        &binding.session,
    ))
    .map_err(|e| e.to_string())?;
    let outbox = ledger
        .notifications
        .store(bound.target.profile().data_dir(), true)
        .map_err(|e| e.to_string())?
        .ok_or("notification store unavailable")?;
    let ttl = u32::try_from(ttl).map_err(|_| "invalid binding TTL")?;
    let id = outbox
        .register_destination(&binding_key, ttl)
        .map_err(|e| e.to_string())?;
    let platform = bound.channel.platform.clone();
    let label = format!("{platform} …{}", &id[id.len() - 6..]);
    targets.push(DestinationBinding {
        info: octos_ui_protocol::notifications::Destination {
            id,
            platform,
            label,
        },
        recipient,
        profile: binding.profile.clone(),
        owner_key,
        outbox,
    });
    Ok(())
}

async fn bound_chats<I: PlatformId>(
    state: &Arc<AppState>,
    id: &ImChannelId<I>,
    entries: &[ServeImBinding<I>],
) -> Result<Vec<ImBinding<I>>, String> {
    if entries.is_empty() {
        return Err("no bindings; bind each chat to a chat session".into());
    }
    let mut result = Vec::with_capacity(entries.len());
    for binding in entries {
        let target = match BoundProfile::verify(state, &binding.profile).await {
            Ok(profile) => BoundChat::verify(profile, SessionKey(binding.session.clone())),
            Err(error) => Err(error),
        }
        .map_err(|error| format!("chat {}: {}", binding.chat, error.message))?;
        result.push(ImBinding {
            channel: id.clone(),
            chat: binding.chat.clone(),
            sender: binding.sender.clone(),
            target,
        });
    }
    // UPCR-2026-R0181A057: register verified bindings before the transport starts.
    state.im_status.register(
        id,
        entries
            .iter()
            .map(|binding| {
                (
                    binding.profile.clone(),
                    super::im_status::masked_target_label(&binding.session),
                )
            })
            .collect(),
    );
    Ok(result)
}

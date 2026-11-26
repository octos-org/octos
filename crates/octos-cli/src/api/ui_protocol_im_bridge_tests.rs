//! T-0653: the IM bridge against a real serve runtime and an existing chat,
//! with a scripted model and a fake channel.
use super::super::external_turns::tests::{Fixture, ScriptedLlm, restart, scripted, serve, unique};
use super::super::tests::test_support::*;
use super::*;
use octos_agent::ToolApprovalRequester;
use std::sync::atomic::{AtomicBool, Ordering};

const BOT: i64 = 900;
const SECOND_CHAT: i64 = ME + 1;
/// A person, and their direct chat with the bot (Telegram gives both one id).
pub(crate) const ME: i64 = 4242;
pub(crate) const SOMEONE: i64 = 5151;
const TTL: Duration = Duration::from_secs(600);
const STOP_TOO_LATE: &str = "Nothing sent before this /stop is running.";

/// A channel that keeps what it was asked to send, and fails sends while
/// `fail` is set.
#[derive(Default)]
pub(crate) struct FakeChannel {
    sent: StdMutex<Vec<(i64, String, Option<i64>)>>,
    fail: AtomicBool,
    lose_ack: AtomicBool,
    /// Callback data for each keyboard in delivery order.
    buttoned: StdMutex<Vec<Vec<String>>>,
    /// Each callback ACK: whether it was an alert.
    pub(crate) acked: StdMutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl ImChannel for FakeChannel {
    fn id(&self) -> ImChannelId {
        ImChannelId {
            platform: "fake".into(),
            bot: BOT,
        }
    }
    async fn send(&self, chat: i64, text: &str, reply_to: Option<i64>) -> eyre::Result<()> {
        if self.fail.load(Ordering::SeqCst) {
            eyre::bail!("the platform did not answer");
        }
        self.sent
            .lock()
            .unwrap()
            .push((chat, text.into(), reply_to));
        Ok(())
    }

    fn buttons(&self) -> bool {
        true
    }

    async fn send_buttons(
        &self,
        _chat: i64,
        _text: &str,
        _reply_to: Option<i64>,
        buttons: &[(String, String)],
    ) -> eyre::Result<Option<i64>> {
        let data = buttons.iter().map(|(_, data)| data.clone()).collect();
        let mut sent = self.buttoned.lock().unwrap();
        sent.push(data);
        Ok(Some(sent.len() as i64))
    }

    async fn edit(&self, chat: i64, _message_id: i64, text: &str) -> eyre::Result<()> {
        self.sent.lock().unwrap().push((chat, text.into(), None));
        Ok(())
    }

    async fn answer_callback(&self, _id: &str, _text: &str, alert: bool) -> eyre::Result<()> {
        self.acked.lock().unwrap().push(alert);
        eyre::ensure!(!self.lose_ack.swap(false, Ordering::SeqCst), "ACK lost");
        Ok(())
    }
}

impl FakeChannel {
    pub(crate) fn take(&self) -> Vec<(i64, String, Option<i64>)> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }
}

/// A text message from me in my chat, sent now.
pub(crate) fn message(id: i64, text: &str) -> ImMessage {
    ImMessage {
        chat: ME,
        direct: true,
        sender: ImSender::Person(ME),
        message_id: Some(id),
        sent_at: Some(Utc::now()),
        text: text.into(),
        attachments: 0,
    }
}

/// A served chat and its scripted model, on a temp profile.
async fn setup(key: &str) -> (tempfile::TempDir, Arc<ScriptedLlm>, Fixture, BoundChat) {
    let dir = tempfile::tempdir().unwrap();
    let llm = scripted();
    let fx = serve(dir.path(), llm.clone()).await;
    let chat = fx.chat(&unique(key)).await;
    (dir, llm, fx, chat)
}

fn binding(chat: i64, sender: i64, target: &BoundChat) -> ImBinding {
    ImBinding {
        channel: FakeChannel::default().id(),
        chat,
        sender,
        target: target.clone(),
    }
}

fn bridge(fx: &Fixture, chats: &[&BoundChat]) -> (Arc<ServeImBridge>, Arc<FakeChannel>) {
    let channel = Arc::new(FakeChannel::default());
    let turns = ExternalTurns::new(fx.state.clone(), fx.ledger.clone(), fx.contracts.clone());
    let bindings = [ME, SECOND_CHAT]
        .into_iter()
        .zip(chats)
        .map(|(id, chat)| binding(id, ME, chat))
        .collect();
    let bridge = ServeImBridge::new(turns, channel.clone(), vec![ME], bindings, TTL).unwrap();
    (bridge, channel)
}

async fn delivered(handled: Handled) -> Delivery {
    match handled {
        Handled::Started(delivery) => delivery.await.unwrap(),
        other => panic!("no turn started: {other:?}"),
    }
}

fn prompts(llm: &ScriptedLlm) -> Vec<String> {
    llm.prompts.lock().unwrap().clone()
}

#[tokio::test]
async fn a_bound_message_runs_once_and_its_result_goes_back_to_its_chat() {
    let (_dir, llm, fx, chat) = setup("im").await;
    let (bridge, channel) = bridge(&fx, &[&chat]);

    assert_eq!(
        delivered(bridge.handle(message(1, "hello")).await).await,
        Delivery::Sent
    );
    assert_eq!(channel.take(), [(ME, "reply: hello".into(), Some(1))]);
    // The model sees the text alone, not where it came from.
    assert_eq!(prompts(&llm), ["hello"]);
    // A redelivery names the turn that ran.
    assert!(matches!(
        bridge.handle(message(1, "hello")).await,
        Handled::Duplicate(TurnRecord::Completed)
    ));
    assert_eq!(prompts(&llm), ["hello"]);
    assert!(channel.take().is_empty());
    // Delivered, the turn is forgotten.
    assert!(fx.entry.reconcile(&fx.profile).await.is_empty());

    let held = bridge.handle(message(2, "hold")).await;
    assert!(matches!(
        bridge.handle(message(3, "/status")).await,
        Handled::Answered
    ));
    assert!(matches!(
        bridge.handle(message(6, "/stop")).await,
        Handled::Answered
    ));
    assert_eq!(delivered(held).await, Delivery::Sent);
    // A message sent before the /stop arrives after it, then the /stop
    // again: its decision stands.
    let late = bridge.handle(message(5, "hold")).await;
    assert!(matches!(
        bridge.handle(message(6, "/stop")).await,
        Handled::Repeated
    ));
    // A /stop sent before that message, arriving late: it does not reach it.
    assert!(matches!(
        bridge.handle(message(4, "/stop")).await,
        Handled::Answered
    ));
    llm.release.add_permits(1);
    assert_eq!(delivered(late).await, Delivery::Sent);
    assert_eq!(
        channel.take(),
        [
            (ME, "A turn is running.".into(), Some(3)),
            (ME, "Stopped.".into(), Some(2)),
            (ME, STOP_TOO_LATE.into(), Some(4)),
            (ME, "reply: hold".into(), Some(5)),
        ]
    );
}

#[tokio::test]
async fn the_bridge_refuses_in_the_chat_what_it_cannot_tie_to_its_one_person() {
    let (_dir, llm, fx, chat) = setup("im").await;
    let second = fx.chat(&unique("im-2")).await;
    let turns = || ExternalTurns::new(fx.state.clone(), fx.ledger.clone(), fx.contracts.clone());
    let elsewhere = ImBinding {
        channel: ImChannelId {
            platform: "fake".into(),
            bot: BOT + 1,
        },
        ..binding(ME, ME, &chat)
    };
    let refused = [
        (vec![], vec![binding(ME, ME, &chat)], "no allowed senders"),
        (
            vec![ME],
            vec![binding(ME, SOMEONE, &chat)],
            "is not allowed",
        ),
        (
            vec![777_000],
            vec![binding(ME, 777_000, &chat)],
            "speaks for many",
        ),
        (vec![ME], vec![elsewhere], "another channel"),
        (
            vec![ME],
            vec![binding(ME, ME, &chat), binding(ME, ME, &second)],
            "bound twice",
        ),
        (
            vec![ME, SOMEONE],
            vec![binding(ME, ME, &chat), binding(SOMEONE, SOMEONE, &chat)],
            "bound to two chats",
        ),
    ];
    for (allowed, bindings, why) in refused {
        let channel = Arc::new(FakeChannel::default());
        let error = ServeImBridge::new(turns(), channel, allowed, bindings, TTL).err();
        assert!(
            error.as_deref().unwrap_or_default().contains(why),
            "{error:?}"
        );
    }

    let (bridge, channel) = bridge(&fx, &[&chat]);
    type Change = fn(&mut ImMessage);
    let refusals: &[(Change, Refusal)] = &[
        (|m| m.chat = SOMEONE, Refusal::UnknownChat),
        (|m| m.direct = false, Refusal::NotDirect),
        (
            |m| m.sender = ImSender::Person(SOMEONE),
            Refusal::NotAllowed,
        ),
        (|m| m.sender = ImSender::Bot(ME), Refusal::NotAllowed),
        (|m| m.sender = ImSender::Chat(ME), Refusal::NotAllowed),
        (|m| m.message_id = None, Refusal::NoMessageId),
        (|m| m.sent_at = None, Refusal::NoPlatformTime),
        (|m| m.sent_at = Some(Utc::now() - TTL * 2), Refusal::Stale),
        (|m| m.attachments = 1, Refusal::Attachment),
        (|m| m.text = "  ".into(), Refusal::Empty),
        (|m| m.text = "/shell ls".into(), Refusal::UnknownCommand),
    ];
    let mut replies = Vec::new();
    for (index, (change, refusal)) in refusals.iter().enumerate() {
        let mut message = message(index as i64 + 1, "hi");
        change(&mut message);
        let chat = message.chat;
        match bridge.handle(message).await {
            Handled::Refused(got) => assert_eq!(&got, refusal),
            other => panic!("{refusal:?} not refused: {other:?}"),
        }
        replies.push(chat);
    }
    let sent = channel.take();
    assert_eq!(
        sent.iter().map(|(chat, ..)| *chat).collect::<Vec<_>>(),
        replies
    );
    assert!(prompts(&llm).is_empty());
    assert!(fx.entry.reconcile(&fx.profile).await.is_empty());
}

#[tokio::test]
async fn a_revoked_chat_gets_no_result() {
    let (_dir, llm, fx, chat) = setup("im").await;
    let (bridge, channel) = bridge(&fx, &[&chat]);

    let held = bridge.handle(message(1, "hold")).await;
    let turn = turn_id_for(&binding(ME, ME, &chat), 1);
    let approval = raise(&fx, &bridge, &chat, &turn, "low");
    let keyboard = projected(&channel, 0).await;
    bridge.revoke(ME).await;
    assert_eq!(
        channel.take(),
        [(ME, "This chat is no longer linked.".into(), None)]
    );
    bridge.handle_callback(press(ME, ME, &keyboard[0])).await;
    assert_eq!(*channel.acked.lock().unwrap(), [true]);
    assert!(!approval.is_finished());
    llm.release.add_permits(1);
    assert_eq!(delivered(held).await, Delivery::Revoked);
    assert!(matches!(
        bridge.handle(message(2, "hello")).await,
        Handled::Refused(Refusal::UnknownChat)
    ));
    assert_eq!(
        channel.take(),
        [(ME, "This chat is not linked to octos.".into(), Some(2))]
    );
    assert_eq!(prompts(&llm), ["hold"]);
}

#[tokio::test]
async fn after_a_restart_a_redelivered_message_runs_nothing_again() {
    let dir = tempfile::tempdir().unwrap();
    let llm = scripted();
    let key = unique("im");
    {
        let fx = serve(dir.path(), llm.clone()).await;
        let chat = fx.chat(&key).await;
        let (bridge, channel) = bridge(&fx, &[&chat]);
        assert_eq!(
            delivered(bridge.handle(message(1, "before")).await).await,
            Delivery::Sent
        );
        // The platform did not take the result: it is not sent again, and
        // the turn stays recorded.
        channel.fail.store(true, Ordering::SeqCst);
        assert_eq!(
            delivered(bridge.handle(message(2, "lost")).await).await,
            Delivery::NotConfirmed
        );
        channel.fail.store(false, Ordering::SeqCst);
        let stopped = bridge.handle(message(4, "hold")).await;
        assert!(matches!(
            bridge.handle(message(5, "/stop")).await,
            Handled::Answered
        ));
        assert_eq!(delivered(stopped).await, Delivery::Sent);
        // Nothing is running: this /stop decides to stop nothing.
        assert!(matches!(
            bridge.handle(message(8, "/stop")).await,
            Handled::Answered
        ));
        // Message 3's turn started, then the server stopped.
        let cut_off = turn_id_for(&binding(ME, ME, &chat), 3);
        let started = octos_core::ui_protocol::TurnStartedEvent {
            session_id: key.clone(),
            turn_id: cut_off.clone(),
            timestamp: Utc::now(),
            topic: None,
        };
        fx.ledger
            .try_append_notification(UiNotification::TurnStarted(started))
            .unwrap();
    }
    let fx = restart(dir.path(), llm.clone()).await;
    let chat = BoundChat::verify(fx.profile.clone(), key.clone()).unwrap();
    let (bridge, channel) = bridge(&fx, &[&chat]);
    let recorded = fx.entry.reconcile(&fx.profile).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(*recorded[0].2.as_ref().unwrap(), TurnRecord::Completed);
    for (id, record) in [
        (1, TurnRecord::Completed),
        (2, TurnRecord::Completed),
        (3, TurnRecord::Orphaned),
        (4, TurnRecord::Interrupted),
    ] {
        match bridge.handle(message(id, "again")).await {
            Handled::Duplicate(got) => assert_eq!(got, record, "message {id}"),
            other => panic!("message {id} handled again: {other:?}"),
        }
    }
    // Both /stops delivered again after a message sent between them (and
    // delayed) started a turn: their decisions stand, and it runs.
    let late = bridge.handle(message(7, "hold")).await;
    for stop in [5, 8] {
        assert!(matches!(
            bridge.handle(message(stop, "/stop")).await,
            Handled::Repeated
        ));
    }
    llm.release.add_permits(1);
    assert_eq!(delivered(late).await, Delivery::Sent);
    assert_eq!(channel.take(), [(ME, "reply: hold".into(), Some(7))]);
    // Nothing ran twice; the stopped turn may end before it reaches the
    // model.
    let seen = prompts(&llm);
    assert_eq!(seen[..2], ["before", "lost"]);
    assert!(matches!(seen[2..].len(), 1 | 2) && seen[2..].iter().all(|p| p == "hold"));
}

#[tokio::test]
async fn a_deleted_chat_runs_nothing_more() {
    let (_dir, llm, fx, first) = setup("im").await;
    let second = fx.chat(&unique("im-2")).await;
    let (bridge, channel) = bridge(&fx, &[&first, &second]);
    let in_chat = |chat, id, text| ImMessage {
        chat,
        ..message(id, text)
    };
    for chat in [ME, SECOND_CHAT] {
        let handled = bridge.handle(in_chat(chat, 1, "hello")).await;
        assert_eq!(delivered(handled).await, Delivery::Sent);
    }

    // Each chat deleted while its message 2 is under way: the first while
    // its turn is admitted, the second after that and before it runs.
    let mut racing = Vec::new();
    for (chat, target, at) in [(ME, &first, ""), (SECOND_CHAT, &second, "/run")] {
        let pause = || Arc::new(tokio::sync::Notify::new());
        let (reached, release) = (pause(), pause());
        let turn = turn_id_for(&binding(chat, ME, target), 2);
        TURN_ADMISSION_TEST_PAUSES.lock().unwrap().insert(
            format!("{}{at}", turn.0),
            (reached.clone(), release.clone()),
        );
        let handled = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.handle(in_chat(chat, 2, "racing")).await }
        });
        reached.notified().await;
        assert!(
            delete_session_as_admin(&fx.state, target.session_id())
                .await
                .is_success()
        );
        release.notify_one();
        racing.push(handled.await.unwrap());
    }
    assert!(matches!(
        racing[0],
        Handled::Refused(Refusal::NotStarted(_))
    ));
    // Admitted, it ends before the model or a tool runs.
    assert_eq!(delivered(racing.remove(1)).await, Delivery::Sent);
    // A message after the delete is refused: its chat is gone.
    match bridge.handle(in_chat(ME, 3, "later")).await {
        Handled::Refused(Refusal::NotStarted(why)) => assert!(why.contains("not a chat"), "{why}"),
        other => panic!("ran after the delete: {other:?}"),
    }
    assert_eq!(prompts(&llm), ["hello", "hello"]);
    assert!(
        channel
            .take()
            .contains(&(SECOND_CHAT, "The turn failed.".into(), Some(2)))
    );
    // Nothing stays recorded.
    assert!(fx.entry.reconcile(&fx.profile).await.is_empty());
}

#[tokio::test]
async fn a_stop_decision_lasts_while_its_stop_can_be_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let fx = serve(dir.path(), scripted()).await;
    let (first, second) = (fx.chat(&unique("im")).await, fx.chat(&unique("im-2")).await);
    // Another chat of mine.
    const MINE: i64 = 4343;
    let bridge = |chat, target, ttl| {
        let turns = ExternalTurns::new(fx.state.clone(), fx.ledger.clone(), fx.contracts.clone());
        let channel = Arc::new(FakeChannel::default());
        let bindings = vec![binding(chat, ME, target)];
        ServeImBridge::new(turns, channel, vec![ME], bindings, ttl)
    };
    assert!(bridge(ME, &first, MAX_TTL + Duration::from_secs(1)).is_err());
    // On one profile: a bridge that accepts a message for a day, and one
    // that accepts it for half a second.
    let day = bridge(ME, &first, MAX_TTL).unwrap();
    let short = bridge(MINE, &second, Duration::from_millis(500)).unwrap();
    let stop = |chat, id, sent_at| ImMessage {
        chat,
        sent_at: Some(sent_at),
        ..message(id, "/stop")
    };
    let now = Utc::now();
    // Sent almost a day ago: accepted for 700 ms more.
    let nearly_a_day_ago = now - MAX_TTL + Duration::from_millis(700);
    // A platform clock 5 s ahead of this host's.
    let ahead = now + Duration::from_secs(5);
    for (bridge, message) in [
        (&short, stop(MINE, 1, now)),
        (&day, stop(ME, 1, nearly_a_day_ago)),
        (&short, stop(MINE, 2, ahead)),
    ] {
        assert!(matches!(bridge.handle(message).await, Handled::Answered));
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // The short bridge's next /stop forgets only the decision that no bridge
    // can accept any more.
    let next = short.handle(stop(MINE, 3, ahead)).await;
    assert!(matches!(next, Handled::Answered));
    let decisions = std::fs::read_dir(fx.profile.data_dir().join(STOPS_DIR));
    assert_eq!(decisions.unwrap().count(), 3);
    let stale = day.handle(stop(ME, 1, nearly_a_day_ago)).await;
    assert!(matches!(stale, Handled::Refused(Refusal::Stale)));
    // Past its own time to live, and past it twice over: reopened with a
    // longer time to live, the short bridge's /stops are still decided.
    let reopened = bridge(MINE, &second, TTL).unwrap();
    for message in [stop(MINE, 1, now), stop(MINE, 2, ahead)] {
        assert!(matches!(reopened.handle(message).await, Handled::Repeated));
    }
}

fn press(chat: i64, sender: i64, data: &str) -> ImCallback {
    ImCallback {
        chat,
        sender: ImSender::Person(sender),
        callback_id: "callback".into(),
        data: data.into(),
    }
}

fn raise(
    fx: &Fixture,
    bridge: &ServeImBridge,
    chat: &BoundChat,
    turn: &TurnId,
    risk: &str,
) -> tokio::task::JoinHandle<ToolApprovalDecision> {
    let tool = format!("im-fixture-{risk}");
    octos_core::ui_protocol::register_tool_approval_risk(&tool, risk);
    let requester = UiProtocolApprovalRequester {
        ws: bridge.turns.test_connection(),
        ledger: fx.ledger.clone(),
        contracts: fx.contracts.clone(),
        state: fx.state.clone(),
        peers_root: fx.profile.data_dir().join("peers"),
        session_id: chat.session_id().clone(),
        turn_id: turn.clone(),
        features: ExternalTurns::ui_features(),
    };
    let request = ToolApprovalRequest {
        tool_id: "fixture".into(),
        tool_name: tool,
        title: "Review".into(),
        body: "Fixture approval".into(),
        command: None,
        cwd: None,
        once_only: false,
        host_tool: None,
    };
    tokio::spawn(async move { requester.request_approval(request).await })
}

/// Wait for a keyboard the fake channel actually received.
async fn projected(channel: &FakeChannel, at: usize) -> Vec<String> {
    until("approval keyboard", || {
        channel.buttoned.lock().unwrap().get(at).cloned()
    })
    .await
}

/// The first send/edit containing ANY needle; two needles cover racing
/// terminal texts ("cancelled" from the interrupt, the sweep's other text).
async fn sent_with(channel: &FakeChannel, needles: &[&str]) {
    until(&format!("channel send/edit containing {needles:?}"), || {
        let sent = channel.sent.lock().unwrap();
        sent.iter()
            .any(|(_, t, _)| needles.iter().any(|n| t.contains(n)))
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn only_the_bound_chat_can_decide_a_live_approval_once() {
    let (_dir, _llm, fx, chat) = setup("im-approval").await;
    let other = fx.chat(&unique("im-other")).await;
    let (bridge, channel) = bridge(&fx, &[&chat, &other]);
    let turn = turn_id_for(&binding(ME, ME, &chat), 1);
    let held = bridge.handle(message(1, "hold")).await;
    let request = |risk| raise(&fx, &bridge, &chat, &turn, risk);
    let click = |chat, sender, data: &str| bridge.handle_callback(press(chat, sender, data));

    let approve = request("low");
    let keyboard = projected(&channel, 0).await;
    for (chat, sender, data) in [
        (SECOND_CHAT, ME, keyboard[0].as_str()),
        (ME, SOMEONE, &keyboard[0]),
        (ME, ME, "imp:unknown:a"),
    ] {
        click(chat, sender, data).await;
    }
    assert_eq!(*channel.acked.lock().unwrap(), [true; 3]);
    assert!(channel.take().is_empty());
    assert!(!approve.is_finished());
    click(ME, ME, &keyboard[0]).await;
    assert_eq!(approve.await.unwrap(), ToolApprovalDecision::Approve);
    sent_with(&channel, &["Approved."]).await;
    click(ME, ME, &keyboard[0]).await;
    assert_eq!(
        *channel.acked.lock().unwrap(),
        [true, true, true, false, true]
    );

    let deny = request("medium");
    let keyboard = projected(&channel, 1).await;
    channel.lose_ack.store(true, Ordering::SeqCst);
    click(ME, ME, &keyboard[1]).await;
    assert_eq!(deny.await.unwrap(), ToolApprovalDecision::Deny);
    sent_with(&channel, &["may not have gone through"]).await;

    let expired = request("low");
    let keyboard = projected(&channel, 2).await;
    bridge.expire_stale_buttons(Utc::now() + APPROVAL_TTL).await;
    sent_with(&channel, &["expired"]).await;
    click(ME, ME, &keyboard[0]).await;
    assert!(!expired.is_finished());
    let risky = request("high");
    sent_with(&channel, &["high-risk"]).await;
    assert_eq!(channel.buttoned.lock().unwrap().len(), 3);
    assert!(!risky.is_finished());

    let _stopped = request("low");
    let keyboard = projected(&channel, 3).await;
    bridge.handle(message(2, "/stop")).await;
    sent_with(&channel, &["no longer open", "was cancelled"]).await;
    click(ME, ME, &keyboard[0]).await;
    assert_eq!(channel.acked.lock().unwrap().last(), Some(&true));
    assert_eq!(delivered(held).await, Delivery::Sent);
}

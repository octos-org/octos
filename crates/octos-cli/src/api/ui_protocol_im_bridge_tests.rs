//! T-0653: the IM bridge against a real serve runtime and an existing chat,
//! with a scripted model and a fake channel.
use super::super::external_turns::tests::{Fixture, ScriptedLlm, scripted, serve, unique};
use super::super::tests::test_support::*;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

const BOT: i64 = 900;
const SECOND_CHAT: i64 = ME + 1;
/// A person, and their direct chat with the bot (Telegram gives both one id).
pub(crate) const ME: i64 = 4242;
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
    let bridge = ServeImBridge::new(
        turns,
        channel.clone(),
        vec![ME],
        bindings,
        TTL,
        fx.state.im_status.clone(),
    )
    .unwrap();
    (bridge, channel)
}

async fn delivered(handled: Handled) -> Delivery {
    match handled {
        Handled::Started(delivery) => delivery.await.unwrap(),
        other => panic!("no turn started: {other:?}"),
    }
}

async fn assert_answered(bridge: &Arc<ServeImBridge>, command: ImMessage) {
    assert!(matches!(bridge.handle(command).await, Handled::Answered));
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
    assert_answered(&bridge, message(3, "/status")).await;
    assert_answered(&bridge, message(6, "/stop")).await;
    assert_eq!(delivered(held).await, Delivery::Sent);
    // A message sent before the /stop arrives after it, then the /stop
    // again: its decision stands.
    let late = bridge.handle(message(5, "hold")).await;
    assert!(matches!(
        bridge.handle(message(6, "/stop")).await,
        Handled::Repeated
    ));
    // A /stop sent before that message, arriving late: it does not reach it.
    assert_answered(&bridge, message(4, "/stop")).await;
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
async fn a_revoked_chat_gets_no_result() {
    let (_dir, llm, fx, chat) = setup("im").await;
    let (bridge, channel) = bridge(&fx, &[&chat]);

    let held = bridge.handle(message(1, "hold")).await;
    let approval = raise(&bridge, &chat, "low");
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

fn press(chat: i64, sender: i64, data: &str) -> ImCallback {
    ImCallback {
        chat,
        sender: ImSender::Person(sender),
        callback_id: "callback".into(),
        data: data.into(),
    }
}

pub(crate) fn raise(
    bridge: &ServeImBridge,
    chat: &BoundChat,
    risk: &str,
) -> tokio::task::JoinHandle<ToolApprovalDecision> {
    let (turn, _) = bridge
        .running_turn(chat.session_id())
        .expect("running IM turn");
    bridge.turns.request_fixture_approval(chat, turn, risk)
}

/// Wait for a keyboard the fake channel actually received.
async fn projected(channel: &FakeChannel, at: usize) -> Vec<String> {
    until("approval keyboard", || {
        channel.buttoned.lock().unwrap().get(at).cloned()
    })
    .await
}

//! T-0637: external turns against a real serve runtime, its durable ledger
//! and existing chats, with a scripted model.
use super::super::tests::test_support::*;
use super::*;

/// A model that answers each prompt with `reply: <prompt>`; on `hold` it
/// waits for `release` first. It records the prompts it saw and the tools it
/// was offered.
pub(crate) struct ScriptedLlm {
    pub(crate) prompts: StdMutex<Vec<String>>,
    tools: StdMutex<Vec<String>>,
    pub(crate) release: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for ScriptedLlm {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        let prompt = messages
            .iter()
            .rfind(|m| m.role == MessageRole::User)
            .map(|m| m.content.clone())
            .unwrap_or_default();
        self.prompts.lock().unwrap().push(prompt.clone());
        (self.tools.lock().unwrap()).extend(tools.iter().map(|tool| tool.name.clone()));
        if prompt.contains("hold") {
            self.release.acquire().await.unwrap().forget();
        }
        Ok(stub_reply(Some(&format!("reply: {prompt}")), Vec::new()))
    }
    fn model_id(&self) -> &str {
        "external-turns-stub"
    }
    fn provider_name(&self) -> &str {
        "stub"
    }
}

pub(crate) fn scripted() -> Arc<ScriptedLlm> {
    Arc::new(ScriptedLlm {
        prompts: StdMutex::default(),
        tools: StdMutex::default(),
        release: tokio::sync::Semaphore::new(0),
    })
}

pub(crate) struct Fixture {
    pub(crate) state: Arc<AppState>,
    pub(crate) _hidden: crate::runtime::chat_workspace::HiddenFixtureCleanup,
    pub(crate) ledger: Arc<UiProtocolLedger>,
    pub(crate) contracts: Arc<UiProtocolContractStores>,
    pub(crate) entry: ExternalTurns,
    pub(crate) profile: BoundProfile,
}

/// A serve process over `dir`: a second one over the same directory is the
/// same server after a restart.
pub(crate) async fn serve(dir: &Path, llm: Arc<ScriptedLlm>) -> Fixture {
    let (state, _, _hidden) = state_with_profile_llm(dir, CHAT_PROFILE, llm).await;
    let ledger = event_ledger(&state).await;
    let contracts = Arc::new(UiProtocolContractStores::default());
    let entry = ExternalTurns::new(state.clone(), ledger.clone(), contracts.clone());
    let profile = BoundProfile::verify(&state, CHAT_PROFILE).await.unwrap();
    Fixture {
        state,
        _hidden,
        ledger,
        contracts,
        entry,
        profile,
    }
}

/// A chat id no other test uses: the turn registry is process-wide.
pub(crate) fn unique(name: &str) -> SessionKey {
    chat_key(&format!("{name}-{}", uuid::Uuid::new_v4().simple()))
}

impl Fixture {
    pub(crate) async fn chat(&self, key: &SessionKey) -> BoundChat {
        create_chat(&self.state, key.clone()).await.unwrap();
        BoundChat::verify(self.profile.clone(), key.clone()).unwrap()
    }
}

impl ExternalTurns {
    pub(crate) fn request_fixture_approval(
        &self,
        chat: &BoundChat,
        turn: TurnId,
        risk: &str,
    ) -> tokio::task::JoinHandle<ToolApprovalDecision> {
        use octos_agent::ToolApprovalRequester;
        let tool = format!("im-fixture-{risk}");
        octos_core::ui_protocol::register_tool_approval_risk(&tool, risk);
        let requester = UiProtocolApprovalRequester {
            ws: self.connection.clone(),
            ledger: self.ledger.clone(),
            contracts: self.contracts.clone(),
            state: self.state.clone(),
            peers_root: chat.profile().data_dir().join("peers"),
            session_id: chat.session_id().clone(),
            turn_id: turn,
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
}

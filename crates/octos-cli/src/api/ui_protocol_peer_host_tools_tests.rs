//! UPCR-2026-035 — host-registered tools of a host-owned app peer:
//! `peer/tools/register` authorization and replacement, exact tool
//! visibility per turn, routing to the host (`peer/tool/call` →
//! `peer/tool/result`), timeouts, and risk gating through the existing
//! approval path.
use super::tests::test_support::{RawRpc, stub_reply, stub_tool_call};
use super::*;

use crate::peers::host_tools::{apply_session_host_tools, resolve_session_host_tools};
use octos_core::ui_protocol::ApprovalRespondParams;

/// Per-test host chat id shared by the retained host-tool scenarios.
fn host_chat() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    thread_local! {
        static CHAT: String = format!("host-hp{}", NEXT.fetch_add(1, Ordering::Relaxed));
    }
    CHAT.with(Clone::clone)
}

/// How long a wait may budget for a turn to reach its next observable step
/// (the model, a `peer/tool/call` frame, an approval event, the peer's
/// `result.md`). These are arrival assertions, not latency contracts, and the
/// Windows CI shard runs this suite noticeably slower than Linux (suite level
/// ~1.5-1.7x, with individual peer-lane waits observed exceeding 60s) —
/// arrival waits of 20-60s popped there repeatedly while the identical tests
/// stayed green on Linux. Budget minutes, not milliseconds.
const TURN_ARRIVAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);

struct Fx {
    // Declared before _tmp: the registration must outlive every use and end
    // before the directory disappears (fields drop in declaration order).
    _cleanup: crate::runtime::chat_workspace::HiddenFixtureCleanup,
    _tmp: tempfile::TempDir,
    state: Arc<AppState>,
    runtime: Arc<crate::runtime::ProfileRuntime>,
    data_dir: PathBuf,
    apps: PathBuf,
    system: SessionKey,
}

async fn fixture() -> Fx {
    fixture_with(|_| {}).await
}

/// The "dev" profile used by both the unit fixture and the scripted e2e
/// fixture: same openai/gpt-4o-mini shape, only the env credential pair
/// differs (test key vs scripted-e2e key).
pub(super) fn dev_profile(env_key: &str, env_value: &str) -> crate::profiles::UserProfile {
    crate::profiles::UserProfile {
        id: "dev".to_string(),
        name: "Dev".to_string(),
        enabled: true,
        data_dir: None,
        parent_id: None,
        public_subdomain: None,
        config: crate::profiles::ProfileConfig {
            llm: Some(crate::profiles::LlmProfileConfig {
                primary: Some(crate::profiles::LlmModelSelectionConfig {
                    family_id: Some("openai".to_string()),
                    model_id: Some("gpt-4o-mini".to_string()),
                    route: Some(crate::profiles::LlmRouteConfig {
                        route_id: None,
                        label: None,
                        base_url: None,
                        api_key_env: Some(env_key.to_string()),
                        api_type: None,
                    }),
                    ..Default::default()
                }),
                fallbacks: Vec::new(),
            }),
            env_vars: [(env_key.to_string(), env_value.to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// [`fixture`], with `setup` applied to the server state first.
async fn fixture_with(setup: impl FnOnce(&mut AppState)) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let cleanup = crate::runtime::chat_workspace::hidden_fixture_cleanup(tmp.path());
    let profile = dev_profile("HOST_TOOLS_TEST_KEY", "test-key");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let runtime = crate::runtime::ProfileRuntime::bootstrap(
        &profile,
        &data_dir,
        None,
        crate::runtime::BootstrapRole::Serve,
    )
    .await
    .expect("bootstrap dev runtime");
    let mut state = AppState::empty_for_tests();
    state.profiles.insert("dev".to_string(), runtime.clone());
    setup(&mut state);
    let apps = tmp.path().join("apps");
    std::fs::create_dir_all(apps.join("news")).unwrap();
    Fx {
        _cleanup: cleanup,
        state: Arc::new(state),
        runtime,
        data_dir,
        apps,
        system: SessionKey::with_profile_topic("dev", "api", &host_chat(), "system"),
        _tmp: tmp,
    }
}

fn ws_connection_for_test(capacity: usize) -> (WsConnection, mpsc::Receiver<WsMessage>) {
    let (tx, rx) = mpsc::channel(capacity);
    (WsConnection::new(tx), rx)
}

fn rpc(method: &str, params: Value) -> RpcRequest<Value> {
    RpcRequest::new("host-1".to_string(), method, params)
}

/// Stage the News app peer; returns its host token.
async fn prepare_news(fx: &Fx) -> String {
    let result = raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "You are the News app's assistant.",
                "names": ["News"],
                "cwd": fx.apps.join("news").to_string_lossy(),
                "session_id": fx.system,
                "memory_namespace": "app/news/acct-1",
                "resume": true,
            }),
        ),
        None,
    )
    .await
    .expect("stage the news peer");
    result["host_token"].as_str().unwrap().to_owned()
}

fn peer_key(fx: &Fx) -> SessionKey {
    SessionKey(format!("{}#peer-news", fx.system.base_key()))
}

fn peers_root(fx: &Fx) -> PathBuf {
    fx.data_dir.join("peers")
}

fn register(fx: &Fx, ws: &WsConnection, token: &str, extra: Value) -> Result<Value, RpcError> {
    let mut params = json!({
        "session_id": fx.system,
        "peer": "news",
        "host_token": token,
    });
    for (key, value) in extra.as_object().unwrap() {
        params[key] = value.clone();
    }
    raw_peer_tools_register(
        ws,
        &fx.state,
        &rpc(APPUI_METHOD_PEER_TOOLS_REGISTER, params),
        None,
    )
}

fn news_list() -> Value {
    json!({
        "name": "news.list",
        "description": "List the latest news items.",
        "input_schema": {"type": "object", "properties": {"topic": {"type": "string"}}},
        "output_schema": {"type": "object"},
        "risk": "read",
        "background": true,
    })
}

fn mail_send() -> Value {
    json!({
        "name": "mail.send",
        "description": "Send a drafted mail.",
        "input_schema": {"type": "object", "required": ["draft_id"]},
        "risk": "destructive",
        "background": true,
    })
}

/// The tool registry one turn of `key` would offer the model.
async fn turn_registry(fx: &Fx, key: &SessionKey, turn: &str) -> octos_agent::ToolRegistry {
    let runtime = crate::runtime::SessionRuntime::bootstrap(&fx.runtime, key.clone(), None)
        .await
        .expect("bound session");
    let mut registry = runtime.tools.snapshot_excluding(&[]);
    let resolved = resolve_session_host_tools(&peers_root(fx), key);
    // The host's own turn: driven by the connection that registered the set.
    let host = crate::peers::host_tools::host_route_connection(&peers_root(fx), "news");
    apply_session_host_tools(&mut registry, &resolved, &peers_root(fx), key, turn, host);
    registry
}

fn sorted_names(registry: &octos_agent::ToolRegistry) -> Vec<String> {
    let mut names = registry.tool_names();
    names.sort();
    names
}

fn call_ctx(id: &str) -> octos_agent::tools::ToolContext {
    octos_agent::tools::ToolContext {
        tool_id: id.to_owned(),
        ..octos_agent::tools::ToolContext::zero()
    }
}

fn frame_json(message: WsMessage) -> Value {
    let WsMessage::Text(text) = message else {
        panic!("expected a text frame");
    };
    serde_json::from_str(text.as_str()).expect("json frame")
}

/// Next notification with `method` (skips any other frame), within
/// [`TURN_ARRIVAL_BUDGET`].
async fn next_frame(rx: &mut mpsc::Receiver<WsMessage>, method: &str) -> Value {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    loop {
        let message = tokio::time::timeout(
            deadline.saturating_duration_since(std::time::Instant::now()),
            rx.recv(),
        )
        .await
        .expect("a frame in time")
        .expect("connection open");
        let frame = frame_json(message);
        if frame["method"] == method {
            return frame["params"].clone();
        }
    }
}

fn answer(fx: &Fx, token: &str, call_id: &str, reply: Value) -> Result<Value, RpcError> {
    let mut params = json!({
        "session_id": fx.system,
        "peer": "news",
        "host_token": token,
        "call_id": call_id,
    });
    for (key, value) in reply.as_object().unwrap() {
        params[key] = value.clone();
    }
    // Answered on the connection that holds the route (the one the call
    // was sent to).
    let host = crate::peers::host_tools::host_route_connection(&peers_root(fx), "news")
        .unwrap_or_default();
    raw_peer_tool_result(
        host,
        &fx.state,
        &rpc(APPUI_METHOD_PEER_TOOL_RESULT, params),
        None,
    )
}

/// A fake host: answers every `peer/tool/call` with `reply(params)`.
fn spawn_fake_host(
    fx: &Fx,
    token: String,
    mut rx: mpsc::Receiver<WsMessage>,
    reply: impl Fn(&Value) -> Value + Send + 'static,
) -> tokio::task::JoinHandle<Vec<Value>> {
    let state = fx.state.clone();
    let system = fx.system.clone();
    let peers_root = peers_root(fx);
    tokio::spawn(async move {
        let mut calls = Vec::new();
        while let Some(message) = rx.recv().await {
            let frame = frame_json(message);
            if frame["method"] != "peer/tool/call" {
                continue;
            }
            let params = frame["params"].clone();
            let mut body = json!({
                "session_id": system,
                "peer": "news",
                "host_token": token,
                "call_id": params["call_id"],
            });
            for (key, value) in reply(&params).as_object().unwrap() {
                body[key] = value.clone();
            }
            let host = crate::peers::host_tools::host_route_connection(&peers_root, "news")
                .unwrap_or_default();
            raw_peer_tool_result(
                host,
                &state,
                &rpc(APPUI_METHOD_PEER_TOOL_RESULT, body),
                None,
            )
            .expect("the kernel accepts the result");
            calls.push(params);
        }
        calls
    })
}

fn audit_rows(fx: &Fx) -> Vec<Value> {
    std::fs::read_to_string(peers_root(fx).join("news/tool_audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn should_time_out_and_cancel_a_call_the_host_never_answers() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let key = peer_key(&fx);
    let (ws, mut rx) = ws_connection_for_test(32);
    register(
        &fx,
        &ws,
        &token,
        json!({ "tools": [news_list()], "call_timeout_ms": 100 }),
    )
    .unwrap();

    let registry = turn_registry(&fx, &key, "turn-1").await;
    let result = registry
        .execute_with_context(&call_ctx("c1"), "news_list", &json!({}))
        .await
        .unwrap();
    assert!(
        !result.success && result.output.contains("timeout"),
        "{}",
        result.output
    );

    let call = next_frame(&mut rx, "peer/tool/call").await;
    let cancel = next_frame(&mut rx, "peer/tool/cancel").await;
    assert_eq!(cancel["call_id"], call["call_id"]);
    assert_eq!(cancel["reason"], "timeout");

    // A late answer is refused and audited.
    let late = answer(
        &fx,
        &token,
        call["call_id"].as_str().unwrap(),
        json!({"ok": true, "data": {}}),
    )
    .expect_err("late result");
    assert_eq!(late.data.unwrap()["kind"], "peer_tool_call_not_found");
    let rows = audit_rows(&fx);
    assert_eq!(rows.last().unwrap()["decision"], "late_result");
    assert_eq!(rows.last().unwrap()["call_id"], call["call_id"]);
    assert!(crate::peers::host_tools::pending_calls_for(&peers_root(&fx), "news").is_empty());

    // With no live host at all the call fails without waiting.
    crate::peers::host_tools::set_host_route(&peers_root(&fx), "news", 0, Arc::new(|_, _| false));
    let result = registry
        .execute_with_context(&call_ctx("c2"), "news_list", &json!({}))
        .await
        .unwrap();
    assert!(
        result.output.contains("host_unavailable"),
        "{}",
        result.output
    );
}

/// The approval bridge the serve turn installs for a `turn/start` on `key`:
/// approvals park on that session (a request context's is the app's own
/// conversation; the peer's own session is where the host surfaces the
/// person-absent approvals).
fn app_approver(
    fx: &Fx,
    key: &SessionKey,
    contracts: &Arc<UiProtocolContractStores>,
    turn: &TurnId,
) -> Arc<dyn octos_agent::ToolApprovalRequester> {
    let (ws, rx) = ws_connection_for_test(64);
    std::mem::forget(rx);
    Arc::new(UiProtocolApprovalRequester {
        ws: Arc::new(ws),
        ledger: Arc::new(UiProtocolLedger::new(64)),
        contracts: contracts.clone(),
        state: fx.state.clone(),
        peers_root: peers_root(fx),
        session_id: key.clone(),
        turn_id: turn.clone(),
        features: ConnectionUiFeatures::default(),
    })
}

async fn wait_for_pending(
    contracts: &UiProtocolContractStores,
    key: &SessionKey,
) -> Vec<ApprovalRequestedEvent> {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        let pending = contracts.approvals.pending_for_session(key);
        if !pending.is_empty() {
            return pending;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no approval was raised");
}

#[tokio::test]
async fn should_run_a_destructive_tool_only_after_the_persons_approval() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let key = peer_key(&fx);
    let (ws, rx) = ws_connection_for_test(32);
    register(&fx, &ws, &token, json!({ "tools": [mail_send()] })).unwrap();
    let host = spawn_fake_host(
        &fx,
        token.clone(),
        rx,
        |_| json!({ "ok": true, "data": {"sent": true} }),
    );
    let registry = Arc::new(turn_registry(&fx, &key, "turn-1").await);
    let args = json!({"draft_id": "d-42"});

    // No interactive client (no approval bridge): refused, the host is not asked.
    let unattended = registry
        .execute_with_context(&call_ctx("c0"), "mail_send", &args)
        .await
        .unwrap();
    assert!(!unattended.success && unattended.output.contains("approval"));

    // With the app's conversation attached: an approval with the exact args.
    let contracts = Arc::new(UiProtocolContractStores::default());
    let turn = TurnId::new();
    let approver = app_approver(&fx, &key, &contracts, &turn);
    let run = {
        let registry = registry.clone();
        let args = args.clone();
        tokio::spawn(
            octos_agent::tools::TOOL_APPROVAL_CTX.scope(approver, async move {
                registry
                    .execute_with_context(&call_ctx("c1"), "mail_send", &args)
                    .await
                    .unwrap()
            }),
        )
    };
    let pending = wait_for_pending(&contracts, &key).await;
    assert_eq!(pending.len(), 1);
    let approval_id = pending[0].approval_id.clone();

    // The system agent cannot answer it (the person answers in the app),
    // even with the peer's session open on the wire.
    crate::peers::peer_wire_registry()
        .register(crate::peers::peer_wire_key("dev", "news"), key.clone());
    let refused = crate::peers::peer_respond_resolve(
        &peers_root(&fx),
        &fx.system.0,
        "dev",
        &contracts,
        &|_, _| panic!("nothing is decided"),
        octos_agent::PeerRespondRequest {
            slug: "news".into(),
            id: Some(approval_id.0.to_string()),
            decision: Some("approve".into()),
            answers: None,
        },
    )
    .expect_err("the system agent may not approve");
    assert!(refused.contains("person in the app"), "{refused}");
    assert_eq!(contracts.approvals.pending_for_session(&key).len(), 1);

    // The person approves on the peer's session: the call runs.
    contracts
        .approvals
        .respond_with_context(ApprovalRespondParams::new(
            key.clone(),
            approval_id,
            ApprovalDecision::Approve,
        ))
        .expect("the person approves");
    let result = run.await.unwrap();
    assert!(result.success, "{}", result.output);

    drop(ws);
    crate::peers::host_tools::set_host_route(&peers_root(&fx), "news", 0, Arc::new(|_, _| false));
    let calls = host.await.unwrap();
    assert_eq!(calls.len(), 1, "only the approved call reached the host");
    assert_eq!(calls[0]["args"], args);
    let decisions: Vec<Value> = audit_rows(&fx)
        .iter()
        .map(|r| r["decision"].clone())
        .collect();
    assert_eq!(
        decisions,
        [json!("approval_unavailable"), json!("approved")]
    );
}

fn news_topics_set() -> Value {
    json!({
        "name": "news.topics_set",
        "description": "Replace the followed topics.",
        "input_schema": {"type": "object", "required": ["topics"]},
        "risk": "act",
        "background": true,
    })
}

fn rpc_error_kind(message: WsMessage) -> Value {
    frame_json(message)["error"]["data"]["kind"].clone()
}

#[tokio::test]
async fn should_never_answer_or_remember_a_host_tool_approval_by_scope() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let key = peer_key(&fx);
    let (ws, rx) = ws_connection_for_test(32);
    register(&fx, &ws, &token, json!({ "tools": [mail_send()] })).unwrap();
    let host = spawn_fake_host(
        &fx,
        token.clone(),
        rx,
        |_| json!({ "ok": true, "data": {} }),
    );
    let registry = Arc::new(turn_registry(&fx, &key, "turn-1").await);
    let contracts = Arc::new(UiProtocolContractStores::default());
    let turn = TurnId::new();

    // A remembered session-wide scope for this tool exists already...
    contracts.scopes.record(
        &key,
        ApprovalScopeKind::from_scope_str("approve_for_session"),
        match_key_for(
            ApprovalScopeKind::from_scope_str("approve_for_session"),
            "mail_send",
            &turn,
        ),
        ApprovalDecision::Approve,
    );
    // ...yet the call still asks the person.
    let run = {
        let registry = registry.clone();
        let approver = app_approver(&fx, &key, &contracts, &turn);
        tokio::spawn(
            octos_agent::tools::TOOL_APPROVAL_CTX.scope(approver, async move {
                registry
                    .execute_with_context(&call_ctx("c1"), "mail_send", &json!({"draft_id": "d-1"}))
                    .await
                    .unwrap()
            }),
        )
    };
    let pending = wait_for_pending(&contracts, &key).await;

    // Answering with a scope decides this call only and records no scope.
    let mut params = ApprovalRespondParams::new(
        key.clone(),
        pending[0].approval_id.clone(),
        ApprovalDecision::Approve,
    );
    params.approval_scope = Some("approve_for_tool".into());
    let fresh = UiProtocolContractStores::default();
    let outcome = contracts
        .approvals
        .respond_with_context(params.clone())
        .unwrap();
    assert!(outcome.context.as_ref().unwrap().once_only);
    assert!(!record_approval_scope(
        &fresh,
        &key,
        params.approval_scope.as_deref(),
        outcome.context.as_ref(),
        ApprovalDecision::Approve,
    ));
    assert!(
        fresh
            .scopes
            .lookup(&key, "mail_send", &TurnId::new())
            .is_none()
    );
    assert!(run.await.unwrap().success);

    // An ordinary approval still records its scope.
    let ordinary = crate::contracts::approvals::RespondedApprovalContext {
        tool_name: "shell".into(),
        turn_id: TurnId::new(),
        once_only: false,
    };
    assert!(record_approval_scope(
        &fresh,
        &key,
        Some("approve_for_tool"),
        Some(&ordinary),
        ApprovalDecision::Approve,
    ));

    drop(ws);
    crate::peers::host_tools::set_host_route(&peers_root(&fx), "news", 0, Arc::new(|_, _| false));
    assert_eq!(host.await.unwrap().len(), 1);
}

// ---------------------------------------------------------------------------
// End to end through `turn/start` → `run_standalone_turn`
// ---------------------------------------------------------------------------

/// A scripted model: on its first call it asks for `tool` with `args`, then
/// ends the turn. Records the tool roster it was offered on every call and
/// the tool result it was given.
struct ScriptedHostToolLlm {
    tool: String,
    args: Value,
    calls: std::sync::atomic::AtomicUsize,
    rosters: std::sync::Mutex<Vec<Vec<String>>>,
    tool_results: std::sync::Mutex<Vec<String>>,
}

impl ScriptedHostToolLlm {
    fn new(tool: &str, args: Value) -> Arc<Self> {
        Arc::new(Self {
            tool: tool.to_owned(),
            args,
            calls: Default::default(),
            rosters: Default::default(),
            tool_results: Default::default(),
        })
    }
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for ScriptedHostToolLlm {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut roster: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
        roster.sort();
        self.rosters.lock().unwrap().push(roster);
        for message in messages {
            if message.role == MessageRole::Tool {
                self.tool_results
                    .lock()
                    .unwrap()
                    .push(message.content.clone());
            }
        }
        if call == 0 {
            let call = stub_tool_call("call_1", &self.tool, self.args.clone());
            Ok(stub_reply(None, vec![call]))
        } else {
            Ok(stub_reply(Some("done"), Vec::new()))
        }
    }

    fn model_id(&self) -> &str {
        "scripted-host-tool"
    }

    fn provider_name(&self) -> &str {
        "stub"
    }
}

/// The e2e fixture: a profile runtime whose model is `llm`, a staged News
/// peer, and the host's connection with the tool set registered on it.
async fn e2e_fixture(llm: Arc<dyn octos_llm::LlmProvider>, tools: Value) -> E2e {
    let tmp = tempfile::tempdir().unwrap();
    let _cleanup = crate::runtime::chat_workspace::hidden_fixture_cleanup(tmp.path());
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(data_dir.join("memory")).unwrap();
    // The profile's (the system agent's) private memory: no app turn, and no
    // foreign turn on an app session, may see it.
    std::fs::write(
        data_dir.join("memory/MEMORY.md"),
        "- PROFILE-PRIVATE-FACT: the owner's bank PIN hint\n",
    )
    .unwrap();
    let runtime = {
        let base = crate::runtime::ProfileRuntime::bootstrap(
            &dev_profile("HOST_TOOLS_E2E_KEY", "k"),
            &data_dir,
            None,
            crate::runtime::BootstrapRole::Serve,
        )
        .await
        .expect("bootstrap");
        // Swap in the scripted model.
        let Ok(mut runtime) = Arc::try_unwrap(base) else {
            panic!("the freshly bootstrapped runtime has one owner");
        };
        runtime.llm = llm.clone();
        Arc::new(runtime)
    };
    let mut state = AppState::empty_for_tests();
    state.profiles.insert("dev".to_string(), runtime.clone());
    state.sessions = Some(Arc::new(tokio::sync::Mutex::new(
        octos_bus::SessionManager::open(&data_dir).unwrap(),
    )));
    let state = Arc::new(state);
    let apps = tmp.path().join("apps");
    std::fs::create_dir_all(apps.join("news")).unwrap();
    let system = SessionKey::with_profile_topic("dev", "api", &host_chat(), "system");
    let prepared = raw_peer_prepare(
        &state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "You are the News app's assistant.",
                "names": ["News"],
                "cwd": apps.join("news").to_string_lossy(),
                "session_id": system,
                "memory_namespace": "app/news/acct-1",
                "resume": true,
            }),
        ),
        None,
    )
    .await
    .expect("prepare");
    let token = prepared["host_token"].as_str().unwrap().to_owned();
    let (ws, rx) = ws_connection_for_test(256);
    let mut params = json!({"session_id": system, "peer": "news", "host_token": token});
    for (key, value) in tools.as_object().unwrap() {
        params[key] = value.clone();
    }
    raw_peer_tools_register(
        &ws,
        &state,
        &rpc(APPUI_METHOD_PEER_TOOLS_REGISTER, params),
        None,
    )
    .expect("register");
    E2e {
        _cleanup,
        _tmp: tmp,
        state,
        data_dir,
        system,
        token,
        ws,
        rx: Some(rx),
    }
}

struct E2e {
    // Cleanup before TempDir: registration ends before the directory goes.
    _cleanup: crate::runtime::chat_workspace::HiddenFixtureCleanup,
    _tmp: tempfile::TempDir,
    state: Arc<AppState>,
    data_dir: PathBuf,
    system: SessionKey,
    token: String,
    ws: WsConnection,
    rx: Option<mpsc::Receiver<WsMessage>>,
}

/// Records every request's full text (system prompt and messages) and ends
/// the turn at once.
#[derive(Default)]
struct RecordingLlm {
    requests: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for RecordingLlm {
    async fn chat(
        &self,
        messages: &[Message],
        _tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        let text = messages
            .iter()
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n---\n");
        self.requests.lock().unwrap().push(text);
        Ok(stub_reply(Some("ok"), Vec::new()))
    }

    fn model_id(&self) -> &str {
        "recording"
    }

    fn provider_name(&self) -> &str {
        "stub"
    }
}

// ---------------------------------------------------------------------------
// `octos serve --host-managed` external clients (UPCR-2026-036)
// ---------------------------------------------------------------------------

fn external_ws(capacity: usize) -> (WsConnection, mpsc::Receiver<WsMessage>) {
    let (ws, rx) = ws_connection_for_test(capacity);
    ws.set_external(true);
    (ws, rx)
}

#[tokio::test]
async fn should_refuse_host_tool_registration_and_results_when_the_connection_is_external() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let params = json!({
        "session_id": fx.system,
        "peer": "news",
        "host_token": token,
        "tools": [news_list()],
    });
    // The gate in front of every external call refuses both methods...
    for method in [
        APPUI_METHOD_PEER_TOOLS_REGISTER,
        APPUI_METHOD_PEER_TOOL_RESULT,
        APPUI_METHOD_PEER_INPUT_REJECT,
    ] {
        let error = super::super::host_managed::external_gate(method, &params, &HashSet::new())
            .unwrap_err();
        assert_eq!(
            error.data.unwrap()["kind"],
            super::super::host_managed::EXTERNAL_METHOD_DENIED
        );
    }
    // ...and so does the handler behind it, even with the peer's host token.
    let (ws, mut rx) = external_ws(8);
    let rpc = RawRpc::new(&fx.state, &ws);
    for (id, method) in [
        ("ext-register", APPUI_METHOD_PEER_TOOLS_REGISTER),
        ("ext-result", APPUI_METHOD_PEER_TOOL_RESULT),
        ("ext-reject", APPUI_METHOD_PEER_INPUT_REJECT),
    ] {
        let mut call_params = params.clone();
        call_params["call_id"] = json!("call-1");
        let features = ConnectionUiFeatures::stdio_defaults();
        assert!(rpc.call(method, features, id, call_params).await);
        assert_eq!(
            rpc_error_kind(rx.recv().await.unwrap()),
            super::super::host_managed::EXTERNAL_METHOD_DENIED
        );
    }
    assert!(matches!(
        crate::peers::host_tools::read_tool_set(&peers_root(&fx), "news"),
        crate::peers::host_tools::StoredToolSet::None
    ));
    assert_eq!(
        crate::peers::host_tools::host_route_connection(&peers_root(&fx), "news"),
        None,
        "an external connection never becomes the peer's host"
    );
}

#[tokio::test]
async fn should_never_give_an_external_turn_a_host_routed_tool_when_one_is_registered() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let key = peer_key(&fx);
    let (host_ws, _host_rx) = ws_connection_for_test(8);
    register(
        &fx,
        &host_ws,
        &token,
        json!({ "tools": [news_list()], "generic_tools": ["grep"] }),
    )
    .unwrap();

    // External clients cannot even name the peer's session...
    for method in ["turn/start", "session/open"] {
        assert!(
            super::super::host_managed::external_gate(
                method,
                &json!({ "session_id": key }),
                &HashSet::new(),
            )
            .is_err()
        );
    }
    // ...an external connection's turn is never the host's...
    let (ext_ws, _ext_rx) = external_ws(8);
    assert_eq!(host_tools_turn_connection(&ext_ws, false), None);
    assert_eq!(
        host_tools_turn_connection(&host_ws, false),
        Some(host_ws.connection_id.0)
    );
    let runtime = crate::runtime::SessionRuntime::bootstrap(&fx.runtime, key.clone(), None)
        .await
        .unwrap();
    let mut external = runtime.tools.snapshot_excluding(&[]);
    apply_session_host_tools(
        &mut external,
        &resolve_session_host_tools(&peers_root(&fx), &key),
        &peers_root(&fx),
        &key,
        "turn-ext",
        host_tools_turn_connection(&ext_ws, false),
    );
    assert!(external.tool_names().is_empty());

    // ...and the external filter drops host-routed tools by origin, even
    // from a registry that holds them next to allowlisted built-ins.
    let mut registry = turn_registry(&fx, &key, "turn-host").await;
    assert_eq!(sorted_names(&registry), vec!["grep", "news_list"]);
    assert_eq!(
        registry.origin("news_list"),
        Some(octos_agent::ToolOrigin::HostRouted)
    );
    super::super::host_managed::confine_external_turn_tools(&mut registry);
    assert_eq!(sorted_names(&registry), vec!["grep"]);
}

#[tokio::test]
async fn should_answer_a_host_tool_approval_only_on_its_connection_when_turn_ids_collide() {
    let fx = fixture().await;
    let token = prepare_news(&fx).await;
    let key = peer_key(&fx);
    let (host_ws, _host_rx) = ws_connection_for_test(64);
    register(&fx, &host_ws, &token, json!({ "tools": [mail_send()] })).unwrap();
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let respond = |session: &SessionKey, approval_id: &ApprovalId| {
        ApprovalRespondParams::new(
            session.clone(),
            approval_id.clone(),
            ApprovalDecision::Approve,
        )
    };
    // A client-chosen turn id another connection also claims.
    let turn = TurnId::new();

    // A host-routed approval whose side-table entry is gone (evicted): the
    // ownership recorded on the approval itself still decides.
    let approval_id = ApprovalId::new();
    let _rx = contracts.approvals.request_runtime_entry(
        ApprovalRequestedEvent::generic(
            key.clone(),
            approval_id.clone(),
            turn.clone(),
            "mail_send",
            "Send mail",
            "draft d",
        ),
        Some(host_ws.connection_id.0),
        true,
        Some(crate::peers::host_tools::route_key(
            &peers_root(&fx),
            "news",
        )),
    );
    assert!(crate::peers::host_tools::host_approval_visible(
        &approval_id.0.to_string(),
        u64::MAX
    ));

    // An external client that used the same turn id: refused.
    let (ext_ws, mut ext_rx) = external_ws(8);
    handle_approval_respond(
        &ext_ws,
        &fx.state,
        &ledger,
        &contracts,
        None,
        Some(ext_ws.connection_id()),
        "e1".into(),
        respond(&key, &approval_id),
    )
    .await;
    assert_eq!(
        rpc_error_kind(ext_rx.recv().await.unwrap()),
        super::super::host_managed::HOST_OWNED_PEER_ANSWER_DENIED
    );
    // Another ordinary connection: refused.
    let (other_ws, mut other_rx) = ws_connection_for_test(8);
    handle_approval_respond(
        &other_ws,
        &fx.state,
        &ledger,
        &contracts,
        None,
        None,
        "o1".into(),
        respond(&key, &approval_id),
    )
    .await;
    assert_eq!(
        rpc_error_kind(other_rx.recv().await.unwrap()),
        "peer_host_connection_only"
    );
    assert_eq!(contracts.approvals.pending_for_session(&key).len(), 1);

    // An ordinary approval on a shared session, raised by the host's turn
    // with the same turn id: an external client cannot answer it either,
    // because it was raised on another connection.
    let shared = SessionKey("dev:api:host#shared".into());
    let shared_id = ApprovalId::new();
    let _shared_rx = contracts.approvals.request_runtime_owned(
        ApprovalRequestedEvent::generic(
            shared.clone(),
            shared_id.clone(),
            turn.clone(),
            "shell",
            "Run",
            "ls",
        ),
        Some(host_ws.connection_id.0),
    );
    handle_approval_respond(
        &ext_ws,
        &fx.state,
        &ledger,
        &contracts,
        None,
        Some(ext_ws.connection_id()),
        "e2".into(),
        respond(&shared, &shared_id),
    )
    .await;
    assert_eq!(
        rpc_error_kind(ext_rx.recv().await.unwrap()),
        super::super::host_managed::EXTERNAL_TURN_DENIED
    );
    assert_eq!(contracts.approvals.pending_for_session(&shared).len(), 1);

    // The host connection answers the host-routed one.
    handle_approval_respond(
        &host_ws,
        &fx.state,
        &ledger,
        &contracts,
        None,
        None,
        "h1".into(),
        respond(&key, &approval_id),
    )
    .await;
    assert!(contracts.approvals.pending_for_session(&key).is_empty());
}

// ---------------------------------------------------------------------------
// Registration adds app tools; the system agent's input goes to the host
// ---------------------------------------------------------------------------

fn send_input_request(message: &str, occurrence: &str) -> octos_agent::PeerSendInputRequest {
    octos_agent::PeerSendInputRequest {
        slug: "news".into(),
        message: message.into(),
        occurrence_id: occurrence.into(),
        inputs: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Cross-app tools: each tool names its owning app, each call its caller
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Round 11: interrupt, host SESSION tool sets, visibility, attended input,
// host drop, write-side confinement
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_cancel_an_in_flight_host_call_when_the_turn_is_interrupted() {
    let llm = ScriptedHostToolLlm::new("news_topics_set", json!({"topics": ["rust"]}));
    let mut e = e2e_fixture(llm.clone(), json!({ "tools": [news_topics_set()] })).await;
    let session = SessionKey(format!("{}#peer-news", e.system.base_key()));
    let mut rx = e.rx.take().unwrap();
    let ledger = Arc::new(UiProtocolLedger::new(256));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let active_turns: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let turn_id = TurnId::new();
    handle_turn_start(
        &e.ws,
        &e.state,
        &ledger,
        &contracts,
        &active_turns,
        &connection_turns,
        None,
        None,
        ConnectionUiFeatures::stdio_defaults(),
        "start-1".into(),
        TurnStartParams {
            session_id: session.clone(),
            turn_id: turn_id.clone(),
            input: vec![InputItem::Text {
                text: "follow rust".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            tool_context: None,
            live_video: false,
            origin: None,
        },
    )
    .await;
    // The host receives the call and is working on it (never answers).
    let call = next_frame(&mut rx, "peer/tool/call").await;
    // The person interrupts the turn.
    handle_turn_interrupt(
        &e.ws,
        &e.state,
        &ledger,
        &active_turns,
        &contracts,
        None,
        "int-1".into(),
        TurnInterruptParams {
            session_id: session.clone(),
            turn_id: turn_id.clone(),
        },
    )
    .await;
    // The host is told to stop that very call. The frame is written by the
    // call's own task when it observes the cancellation; nothing here joins
    // that task, so on a loaded runner the frame can land after the turn's
    // terminal and ack are already out (#2638). The pending set empties in
    // the same synchronous block that writes the frame, so wait for that
    // first — up to 20 s, well inside the 30 s call timeout, so a timeout
    // is not what can have emptied it; if that race were ever lost anyway,
    // the `reason` assert below is the backstop.
    let peers_root = e.data_dir.join("peers");
    let mut cancelled = false;
    for _ in 0..1000 {
        if crate::peers::host_tools::pending_calls_for(&peers_root, "news").is_empty() {
            cancelled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        cancelled,
        "the interrupted call is still pending after the 20 s drain wait"
    );
    let cancel = next_frame(&mut rx, "peer/tool/cancel").await;
    assert_eq!(cancel["call_id"], call["call_id"]);
    assert_eq!(cancel["reason"], "cancelled");
    // ...and the call ends as an unknown outcome (it is not resent later).
    // The row is written by the call task when it observes the cancellation,
    // so like the cancel frame it is an arrival the loaded shard can delay.
    let mut unknown = false;
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while !unknown && std::time::Instant::now() < deadline {
        let audit =
            std::fs::read_to_string(peers_root.join("news/tool_audit.jsonl")).unwrap_or_default();
        unknown = audit.contains("\"outcome\":\"unknown\"");
        if !unknown {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    assert!(unknown, "the interrupted call is audited as unknown");
    assert!(crate::peers::host_tools::pending_calls_for(&peers_root, "news").is_empty());
}

/// A model that never answers, so a stop cuts its call off.
struct HangingLlm(std::sync::atomic::AtomicBool);

#[async_trait::async_trait]
impl octos_llm::LlmProvider for HangingLlm {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        std::future::pending().await
    }

    fn model_id(&self) -> &str {
        "hanging"
    }

    fn provider_name(&self) -> &str {
        "stub"
    }
}

/// Where the person stops the turn.
enum StopAt {
    /// While the host works on a call: the model call that asked for it has
    /// returned.
    HostCall,
    /// While this model's first call is still unanswered.
    ModelCall(Arc<HangingLlm>),
}

/// The data of the turn's terminal. Every connection receives it as its v2
/// projection (`projection/envelope` with a `turn_terminal` payload); the
/// source `turn/error` record never goes on the wire.
async fn next_turn_terminal(rx: &mut mpsc::Receiver<WsMessage>) -> Value {
    loop {
        let frame = next_frame(rx, "projection/envelope").await;
        if frame["payload"]["type"] == "turn_terminal" {
            return frame["payload"]["data"].clone();
        }
    }
}

/// Start one turn on the News peer session, stop it at `at`, and return the
/// interrupted terminal's data.
async fn interrupted_terminal(e: &mut E2e, at: StopAt) -> Value {
    let session = SessionKey(format!("{}#peer-news", e.system.base_key()));
    let mut rx = e.rx.take().unwrap();
    let ledger = Arc::new(UiProtocolLedger::new(256));
    let contracts = Arc::new(UiProtocolContractStores::default());
    let active_turns: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let turn_id = TurnId::new();
    handle_turn_start(
        &e.ws,
        &e.state,
        &ledger,
        &contracts,
        &active_turns,
        &connection_turns,
        None,
        None,
        ConnectionUiFeatures::stdio_defaults(),
        "start-1".into(),
        TurnStartParams {
            session_id: session.clone(),
            turn_id: turn_id.clone(),
            input: vec![InputItem::Text {
                text: "follow rust".into(),
            }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            tool_context: None,
            live_video: false,
            origin: None,
        },
    )
    .await;
    match at {
        StopAt::HostCall => {
            next_frame(&mut rx, "peer/tool/call").await;
        }
        StopAt::ModelCall(llm) => {
            let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
            while !llm.0.load(std::sync::atomic::Ordering::SeqCst) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the model was never called"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
    handle_turn_interrupt(
        &e.ws,
        &e.state,
        &ledger,
        &active_turns,
        &contracts,
        None,
        "int-1".into(),
        TurnInterruptParams {
            session_id: session,
            turn_id,
        },
    )
    .await;
    let terminal = next_turn_terminal(&mut rx).await;
    assert_eq!(terminal["outcome"], "interrupted");
    assert_eq!(terminal["error"]["code"], "interrupted");
    terminal
}

/// The model call that asked for a host tool had returned and been recorded
/// when the person stopped the turn: the interrupted terminal carries the
/// turn's exact usage.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_carry_the_exact_usage_on_a_turn_stopped_between_model_calls() {
    let llm = ScriptedHostToolLlm::new("news_topics_set", json!({"topics": ["rust"]}));
    let mut e = e2e_fixture(llm, json!({ "tools": [news_topics_set()] })).await;
    let terminal = interrupted_terminal(&mut e, StopAt::HostCall).await;
    assert_eq!(
        terminal["token_usage"],
        json!({"input_tokens": 1, "output_tokens": 1})
    );
}

/// A stop during a model call cuts it off before the provider reported its
/// figures: the terminal leaves `token_usage` out (unknown) instead of
/// reporting what was recorded so far as the total.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_leave_the_usage_unknown_on_a_turn_stopped_during_a_model_call() {
    let llm = Arc::new(HangingLlm(Default::default()));
    let mut e = e2e_fixture(llm.clone(), json!({ "tools": [news_topics_set()] })).await;
    let terminal = interrupted_terminal(&mut e, StopAt::ModelCall(llm)).await;
    assert!(
        terminal.get("token_usage").is_none(),
        "an absent token_usage means unknown: {terminal}"
    );
}

// ---------------------------------------------------------------------------
// #2567 post-approval follow-ups (N1–N4)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// #2618 — `peer/input/reject`: the host refuses a `peer/input`
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// The shared peer conversation: the person and the system agent both drive
// the host-owned peer's own session, and each turn says who is speaking.
// ---------------------------------------------------------------------------

/// Every frame a connection receives, kept for inspection.
type Frames = Arc<std::sync::Mutex<Vec<Value>>>;

fn collect_frames(mut rx: mpsc::Receiver<WsMessage>) -> Frames {
    let frames: Frames = Default::default();
    let sink = frames.clone();
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if let WsMessage::Text(text) = message {
                if let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) {
                    sink.lock().unwrap().push(frame);
                }
            }
        }
    });
    frames
}

/// The first frame matching `pick`, within [`TURN_ARRIVAL_BUDGET`].
async fn wait_frame(frames: &Frames, pick: impl Fn(&Value) -> bool) -> Value {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        if let Some(frame) = frames.lock().unwrap().iter().find(|f| pick(f)) {
            return frame.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no matching frame in {:?}", frames.lock().unwrap());
}

/// One `turn/start` on `session` from `ws`, with the contract stores
/// (approvals, questions) its requesters park on; whether it was admitted.
#[allow(clippy::too_many_arguments)]
async fn start_turn(
    e: &E2e,
    ws: &WsConnection,
    active_turns: &SharedActiveTurns,
    contracts: &Arc<UiProtocolContractStores>,
    request_id: &str,
    session: &SessionKey,
    turn_id: &TurnId,
    text: &str,
    origin: Option<octos_core::ui_protocol::TurnOrigin>,
) -> bool {
    let connection_turns: SharedConnectionTurns = Arc::new(TokioMutex::new(HashMap::new()));
    handle_turn_start(
        ws,
        &e.state,
        &Arc::new(UiProtocolLedger::new(256)),
        contracts,
        active_turns,
        &connection_turns,
        None,
        None,
        ConnectionUiFeatures::stdio_defaults(),
        request_id.into(),
        TurnStartParams {
            session_id: session.clone(),
            turn_id: turn_id.clone(),
            input: vec![InputItem::Text { text: text.into() }],
            media: Vec::new(),
            topic: None,
            rewrite_for: None,
            reasoning_effort: None,
            tool_context: None,
            live_video: false,
            origin,
        },
    )
    .await
}

/// The peer's `result.md` once turn `turn_id` wrote it.
async fn wait_result(e: &E2e, turn_id: &TurnId) -> String {
    let path = e.data_dir.join("peers/news/result.md");
    let needle = format!("turn_id: {}", turn_id.0);
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        if let Ok(body) = std::fs::read_to_string(&path) {
            if body.contains(&needle) {
                return body;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("turn {turn_id:?} never wrote the peer's result");
}

fn shared_peer(e: &E2e) -> SessionKey {
    SessionKey(format!("{}#peer-news", e.system.base_key()))
}

/// A model whose first call waits until the test releases it.
#[derive(Default)]
struct GatedLlm {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for GatedLlm {
    async fn chat(
        &self,
        _messages: &[Message],
        _tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(stub_reply(Some("ok"), Vec::new()))
    }

    fn model_id(&self) -> &str {
        "gated"
    }

    fn provider_name(&self) -> &str {
        "stub"
    }
}

// ---------------------------------------------------------------------------
// UPCR-2026-034, the parallel person context with shared history: the
// person's lane (a request context opened with `share_history`) runs in
// parallel with the peer's own session (the system agent's lane), and each
// lane's turns see the other's recent rows, read-only.
// ---------------------------------------------------------------------------

/// Open request context `context_id` of the News peer from `caller`, with
/// `extra` params (e.g. `share_history`).
fn open_context_from(
    e: &E2e,
    caller: Option<&WsConnection>,
    context_id: &str,
    extra: Value,
) -> Result<Value, RpcError> {
    let mut params = json!({"session_id": e.system, "peer": "news", "context_id": context_id,
                            "host_token": e.token});
    for (key, value) in extra.as_object().unwrap() {
        params[key] = value.clone();
    }
    raw_peer_context_open_from(
        &e.state,
        &rpc(APPUI_METHOD_PEER_CONTEXT_OPEN, params),
        None,
        caller,
    )
}

fn sharing_context(e: &E2e, context_id: &str) -> SessionKey {
    let opened = open_context_from(
        e,
        Some(&e.ws),
        context_id,
        json!({"share_history": {"last_n": 10}}),
    )
    .expect("the host opens a sharing context");
    assert_eq!(
        opened["share_history"],
        json!({"last_n": 10, "max_bytes": crate::peers::shared_history::SHARE_HISTORY_DEFAULT_MAX_BYTES})
    );
    serde_json::from_value(opened["session_id"].clone()).unwrap()
}

/// Every file under `root` whose bytes contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read(&path)
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
            {
                hits.push(path);
            }
        }
    }
    hits
}

/// The system agent's `peer/input` turn id for `text`.
async fn peer_input_turn_id(e: &E2e, frames: &Frames, text: &str, occurrence: &str) -> TurnId {
    deliver_peer_send_input(
        "dev",
        &e.data_dir.join("peers"),
        &e.system.0,
        &TurnId::new(),
        send_input_request(text, occurrence),
        None,
    )
    .expect("delivered to the host");
    let input = wait_frame(frames, |f| {
        f["method"] == "peer/input" && f["params"]["text"].as_str() == Some(text)
    })
    .await;
    serde_json::from_value(input["params"]["turn_id"].clone()).unwrap()
}

/// Start a turn, retrying while the session is still finishing its last one.
#[allow(clippy::too_many_arguments)]
async fn start_turn_when_free(
    e: &E2e,
    active: &SharedActiveTurns,
    request_id: &str,
    session: &SessionKey,
    turn_id: &TurnId,
    text: &str,
    origin: Option<octos_core::ui_protocol::TurnOrigin>,
) {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    let mut attempt = 0usize;
    while std::time::Instant::now() < deadline {
        if start_turn(
            e,
            &e.ws,
            active,
            &Arc::new(UiProtocolContractStores::default()),
            &format!("{request_id}-{attempt}"),
            session,
            turn_id,
            text,
            origin.clone(),
        )
        .await
        {
            return;
        }
        attempt += 1;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("turn {request_id} was never admitted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_show_each_lane_the_others_recent_turns_without_persisting_them() {
    let llm = Arc::new(RecordingLlm::default());
    let mut e = e2e_fixture(llm.clone(), json!({ "tools": [] })).await;
    let frames = collect_frames(e.rx.take().unwrap());
    let peer = shared_peer(&e);
    let context = sharing_context(&e, "ui-1");
    let active: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));

    // The system agent's lane: a peer/input turn on the peer's own session.
    let input_turn = peer_input_turn_id(&e, &frames, "SUMMARIZE_TODAY", "call_1").await;
    start_turn_when_free(
        &e,
        &active,
        "s1",
        &peer,
        &input_turn,
        "SUMMARIZE_TODAY",
        None,
    )
    .await;
    let result = wait_result(&e, &input_turn).await;
    assert!(result.contains("\norigin: system_agent\n"), "{result}");

    // The person's lane: no origin needed, the kernel labels it the person's,
    // and the model sees the system agent's conversation read-only.
    let person_turn = TurnId::new();
    start_turn_when_free(
        &e,
        &active,
        "p1",
        &context,
        &person_turn,
        "what's new?",
        None,
    )
    .await;
    let result = wait_result(&e, &person_turn).await;
    assert!(
        result.contains("\norigin: person\ncontext: ui-1\n"),
        "{result}"
    );
    assert!(
        gathered_peer_result("news", &result).is_some(),
        "peer_gather accepts the person context's round: {result}"
    );
    let request = llm.requests.lock().unwrap()[1].clone();
    assert!(
        request.contains("<shared_history lane=\"system_agent\" read_only=\"true\">"),
        "{request}"
    );
    assert!(
        request.contains("Recent turns in the system agent's conversation with this app"),
        "{request}"
    );
    assert!(
        request.contains("[from the system agent] SUMMARIZE_TODAY"),
        "{request}"
    );
    assert!(request.contains("[the app agent] ok"), "{request}");
    assert!(
        request.contains("[from the person] what's new?"),
        "{request}"
    );

    // The reverse: the system agent's next turn sees the person's lane.
    let second_input = peer_input_turn_id(&e, &frames, "CHECK_MAIL", "call_2").await;
    start_turn_when_free(&e, &active, "s2", &peer, &second_input, "CHECK_MAIL", None).await;
    wait_result(&e, &second_input).await;
    let request = llm.requests.lock().unwrap()[2].clone();
    assert!(
        request.contains("<shared_history lane=\"person\" read_only=\"true\">"),
        "{request}"
    );
    assert!(
        request.contains("Recent turns in the person's conversation with this app"),
        "{request}"
    );
    assert!(
        request.contains("[from the person] what's new?"),
        "{request}"
    );
    // Its own lane's rows come from its own transcript, not the block.
    assert_eq!(
        request.matches("SUMMARIZE_TODAY").count(),
        1,
        "the peer's own row is not repeated in the block: {request}"
    );

    // The block rides on the prompt only: neither lane's transcript nor
    // context ledger (nor any other file) holds it.
    let root = e.data_dir.parent().unwrap().to_path_buf();
    assert_eq!(
        files_containing(&root, "<shared_history"),
        Vec::<PathBuf>::new()
    );
    // Each lane keeps its own transcript.
    let ctx_rows = files_containing(&root, "[from the person] what's new?");
    assert!(!ctx_rows.is_empty());
    assert!(
        files_containing(&root, "CHECK_MAIL")
            .iter()
            .all(|path| !ctx_rows.contains(path)
                || path.extension().is_none_or(|ext| ext != "jsonl")),
        "the system agent's rows are not in the person's transcript"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_run_the_person_lane_while_the_system_agent_lane_is_busy() {
    let llm = Arc::new(GatedLlm::default());
    let mut e = e2e_fixture(llm.clone(), json!({ "tools": [] })).await;
    let frames = collect_frames(e.rx.take().unwrap());
    let peer = shared_peer(&e);
    let context = sharing_context(&e, "ui-1");
    let active: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let contracts = Arc::new(UiProtocolContractStores::default());

    // The system agent's turn holds the model.
    let input_turn = peer_input_turn_id(&e, &frames, "SUMMARIZE_TODAY", "call_1").await;
    assert!(
        start_turn(
            &e,
            &e.ws,
            &active,
            &contracts,
            "s1",
            &peer,
            &input_turn,
            "SUMMARIZE_TODAY",
            None
        )
        .await
    );
    tokio::time::timeout(TURN_ARRIVAL_BUDGET, llm.entered.notified())
        .await
        .expect("the system agent's turn reached the model");

    // The person's turn is admitted at once (no turn_in_progress) and ends
    // while the system agent's turn is still running.
    let person_turn = TurnId::new();
    assert!(
        start_turn(
            &e,
            &e.ws,
            &active,
            &contracts,
            "p1",
            &context,
            &person_turn,
            "hello",
            None
        )
        .await,
        "the person's lane is not blocked by the system agent's"
    );
    let result = wait_result(&e, &person_turn).await;
    assert!(result.contains("\nturn: 1\n"), "{result}");
    assert!(
        active
            .lock()
            .await
            .get(&peer)
            .is_some_and(|turn| turn.turn_id == input_turn),
        "the system agent's turn is still in flight"
    );
    // And a second person turn only waits for the first person turn.
    let next_person = TurnId::new();
    start_turn_when_free(&e, &active, "p2", &context, &next_person, "more", None).await;
    wait_result(&e, &next_person).await;
    // The person's rounds alone queue no synthesis on the system agent: they
    // are recorded as covered.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(matches!(
        read_peer_fleet_synthesis_marks(&e.data_dir.join("peers"), &e.system.0),
        FleetSynthesisMarks::Rounds(ref rounds) if rounds.get("news") == Some(&2)
    ));
    assert_eq!(
        crate::autonomy::agent_orchestrator::default_agent_orchestrator()
            .pending_continuation_count_for_session_for_test(&e.system, "dev"),
        0,
        "no synthesis turn queued on the system agent"
    );

    llm.release.notify_one();
    let result = wait_result(&e, &input_turn).await;
    assert!(result.contains("\nturn: 3\n"), "{result}");
    assert!(result.contains("\norigin: system_agent\n"), "{result}");
    let dir = e.data_dir.join("peers/news");
    // (`turns.txt` is appended just after `result.md`.)
    let mut turns = String::new();
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        turns = std::fs::read_to_string(dir.join("turns.txt")).unwrap();
        if turns.lines().count() >= 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(turns.lines().count(), 3, "{turns}");
    for (round, turn) in [(1, &person_turn), (2, &next_person), (3, &input_turn)] {
        let body = std::fs::read_to_string(dir.join(format!("result-{round}.md"))).unwrap();
        assert!(body.contains(&format!("turn_id: {}", turn.0)), "{body}");
    }
}

/// The model of the running-turn tests. Records each request's text. Its
/// turn's own message decides: "SEND_IT" says a sentence and calls
/// `mail_send` (then "done" after the tool result); "HOLD" waits until the
/// test releases it; anything else answers "ok".
#[derive(Default)]
struct LaneLlm {
    requests: std::sync::Mutex<Vec<String>>,
    held: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl LaneLlm {
    /// The recorded request whose text contains `needle`.
    fn request_with(&self, needle: &str) -> String {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .find(|request| request.contains(needle))
            .cloned()
            .unwrap_or_else(|| panic!("no request contains {needle:?}"))
    }
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for LaneLlm {
    async fn chat(
        &self,
        messages: &[Message],
        _tools: &[octos_llm::ToolSpec],
        _config: &octos_llm::ChatConfig,
    ) -> eyre::Result<octos_llm::ChatResponse> {
        let text = messages
            .iter()
            .map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n---\n");
        self.requests.lock().unwrap().push(text);
        let own = messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::User && m.content.starts_with("[from "))
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let after_tool = messages.last().is_some_and(|m| m.role == MessageRole::Tool);
        let reply = |content: &str| stub_reply(Some(content), Vec::new());
        if own.contains("SEND_IT") && !after_tool {
            let send = stub_tool_call(
                "call_send",
                "mail_send",
                json!({"draft_id": "d-secret-args"}),
            );
            return Ok(stub_reply(Some("Sending the mail now."), vec![send]));
        }
        if own.contains("SEND_IT") {
            return Ok(reply("done"));
        }
        if own.contains("HOLD") {
            self.held.notify_one();
            self.release.notified().await;
        }
        Ok(reply("ok"))
    }

    fn model_id(&self) -> &str {
        "lane"
    }

    fn provider_name(&self) -> &str {
        "stub"
    }
}

/// Wait (bounded) until `session` has a pending approval in `contracts`.
async fn wait_for_pending_approval(
    contracts: &UiProtocolContractStores,
    session: &SessionKey,
) -> Vec<ApprovalRequestedEvent> {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        let pending = contracts.approvals.pending_for_session(session);
        if !pending.is_empty() {
            return pending;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the turn never asked for an approval");
}

/// Wait (bounded) until the turn's live draft holds `needle`.
///
/// The draft is appended by the turn-loop task as it consumes the turn's
/// progress events, while the pending approval is inserted by the agent
/// task itself. On a loaded runner (merge-group run 41804229471) the
/// approval can become visible BEFORE the consumer has folded the streamed
/// text into the draft, so a test that synchronizes only on the approval
/// can read an empty draft and lose the `(in progress)` row. The draft is
/// the actual precondition of the shared-history assertion, so wait for
/// the draft directly — a bounded condition poll, never a fixed sleep.
async fn wait_for_live_draft(session: &SessionKey, turn_id: &TurnId, needle: &str) {
    let deadline = std::time::Instant::now() + TURN_ARRIVAL_BUDGET;
    while std::time::Instant::now() < deadline {
        if btw_live_draft_tail(session, turn_id).contains(needle) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the turn's live draft never showed {needle:?}");
}

/// The shared-history markers of a running turn, which no file may hold.
fn assert_no_block_persisted(e: &E2e) {
    let root = e.data_dir.parent().unwrap().to_path_buf();
    for needle in ["<shared_history", "[turn status]", "(in progress)"] {
        assert_eq!(
            files_containing(&root, needle),
            Vec::<PathBuf>::new(),
            "{needle} was persisted"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn should_show_the_person_lane_a_system_agent_turn_waiting_for_approval() {
    let llm = Arc::new(LaneLlm::default());
    let mut e = e2e_fixture(llm.clone(), json!({ "tools": [mail_send()] })).await;
    let frames = collect_frames(e.rx.take().unwrap());
    let peer = shared_peer(&e);
    let context = sharing_context(&e, "ui-1");
    let active: SharedActiveTurns = Arc::new(TokioMutex::new(HashMap::new()));
    let contracts = Arc::new(UiProtocolContractStores::default());

    // The system agent's turn parks on the approval of a destructive tool.
    let input_turn = peer_input_turn_id(&e, &frames, "SEND_IT", "call_1").await;
    assert!(
        start_turn(
            &e,
            &e.ws,
            &active,
            &contracts,
            "s1",
            &peer,
            &input_turn,
            "SEND_IT",
            None
        )
        .await
    );
    let pending = wait_for_pending_approval(&contracts, &peer).await;
    // The approval being pending does not imply the streamed text has been
    // folded into the live draft (different tasks, see `wait_for_live_draft`).
    wait_for_live_draft(&peer, &input_turn, "Sending the mail now.").await;

    // Meanwhile the person's lane sees the running turn: its request, what
    // it said so far, and what it waits on (the tool's name, no arguments).
    let person_turn = TurnId::new();
    start_turn_when_free(
        &e,
        &active,
        "p1",
        &context,
        &person_turn,
        "what is the agent doing?",
        None,
    )
    .await;
    wait_result(&e, &person_turn).await;
    let request = llm.request_with("[from the person] what is the agent doing?");
    let block = request
        .split("\n---\n")
        .find(|part| part.starts_with("<shared_history lane=\"system_agent\""))
        .unwrap_or_else(|| panic!("no block: {request}"))
        .to_owned();
    let rows: Vec<&str> = block
        .lines()
        .filter(|line| line.starts_with("- "))
        .map(|line| line.split_once("Z ").unwrap().1)
        .collect();
    assert_eq!(
        rows,
        [
            "[from the system agent] SEND_IT",
            "[the app agent] (in progress) Sending the mail now.",
            "[turn status] still running, waiting for approval: mail_send",
        ],
        "{block}"
    );
    assert!(!block.contains("d-secret-args"), "{block}");

    // Declined: the turn ends, and the next block shows it as finished rows.
    contracts
        .approvals
        .respond_with_context(ApprovalRespondParams::new(
            peer.clone(),
            pending[0].approval_id.clone(),
            ApprovalDecision::Deny,
        ))
        .expect("the person declines");
    wait_result(&e, &input_turn).await;
    let next_turn = TurnId::new();
    start_turn_when_free(&e, &active, "p2", &context, &next_turn, "and now?", None).await;
    wait_result(&e, &next_turn).await;
    let request = llm.request_with("[from the person] and now?");
    assert!(
        request.contains("[from the system agent] SEND_IT\n"),
        "{request}"
    );
    assert!(request.contains("[the app agent] done\n"), "{request}");
    assert!(!request.contains("[turn status]"), "{request}");
    assert!(!request.contains("(in progress)"), "{request}");
    assert_no_block_persisted(&e);
}

// ── #2605: the durable host-only kernel tool list of a host session ─────

// ---------------------------------------------------------------------------
// UPCR-2026-034 `peer/purge` (#2604)
// ---------------------------------------------------------------------------

/// `peer/purge` of the News peer from `ws`, on the process-wide turn registry.
async fn purge(
    state: &Arc<AppState>,
    ws: &WsConnection,
    system: &SessionKey,
    peer: &str,
    token: &str,
) -> Result<Value, RpcError> {
    let ledger = Arc::new(UiProtocolLedger::new(64));
    let contracts = Arc::new(UiProtocolContractStores::default());
    peer_purge::raw_peer_purge(
        ws,
        state,
        &ledger,
        &contracts,
        &active_turns_registry(),
        &rpc(
            APPUI_METHOD_PEER_PURGE,
            json!({"session_id": system, "peer": peer, "host_token": token}),
        ),
        None,
    )
    .await
}

/// The same for a peer whose workspace the kernel provisioned (what a peer
/// staged without `cwd` gets): attempt one erases the workspace before the
/// purge stops, so the retry must treat the gone workspace as already
/// erased instead of refusing it forever. The workspace is staged under the
/// kernel's provisioned root directly, so the branch is taken on every
/// platform (a macOS tempdir's `/var` symlink would otherwise misroute a
/// data-dir-relative path to the kept branch).
#[cfg(unix)]
#[tokio::test]
async fn should_finish_a_retry_when_an_earlier_attempt_erased_the_provisioned_workspace() {
    use std::os::unix::fs::PermissionsExt;

    let fx = fixture().await;
    let provisioned = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/acct-1");
    std::fs::create_dir_all(&provisioned).unwrap();
    let prepared = raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "You are the Mail app's assistant.",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/acct-1",
                "cwd": provisioned.to_string_lossy(),
            }),
        ),
        None,
    )
    .await
    .expect("stage the mail peer");
    let token = prepared["host_token"].as_str().unwrap().to_owned();
    assert_eq!(
        prepared["cwd"].as_str().unwrap(),
        provisioned.to_string_lossy()
    );
    // The peer's memory namespace holds a file, made unremovable.
    let ns_root =
        crate::runtime::memory_namespace::memory_namespace_root(&fx.data_dir, "app/mail/acct-1");
    std::fs::create_dir_all(&ns_root).unwrap();
    std::fs::write(ns_root.join("MEMORY.md"), "- the account's fact\n").unwrap();
    std::fs::set_permissions(&ns_root, std::fs::Permissions::from_mode(0o555)).unwrap();

    let (ws, _rx) = ws_connection_for_test(8);
    let error = purge(&fx.state, &ws, &fx.system, "mail", &token)
        .await
        .unwrap_err();
    let data = error.data.unwrap();
    assert_eq!(data["kind"], "peer_purge_incomplete");
    assert!(!provisioned.exists(), "the attempt erased the workspace");

    // The retry: the gone workspace must not fail it again.
    std::fs::set_permissions(&ns_root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let result = purge(&fx.state, &ws, &fx.system, "mail", &token)
        .await
        .expect("the retry finishes the purge");
    assert_eq!(result["erased"]["workspace"], "erased", "{result}");
    assert_eq!(result["errors"], json!([]), "{result}");
    assert!(!ns_root.exists());
    assert!(!peers_root(&fx).join("mail").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn should_rescan_state1_residue_with_the_persisted_owner_intent() {
    use std::os::unix::fs::PermissionsExt;

    let fx = fixture().await;
    let provisioned = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/acct-1");
    std::fs::create_dir_all(&provisioned).unwrap();
    let prepared = raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "You are the Mail app's assistant.",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/acct-1",
                "cwd": provisioned.to_string_lossy(),
            }),
        ),
        None,
    )
    .await
    .expect("stage the mail peer");
    let token = prepared["host_token"].as_str().unwrap().to_owned();
    let peer_dir = peers_root(&fx).join("mail");
    let blocked = peer_dir.join("blocked");
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("residue"), b"partial erase").unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let (ws, _rx) = ws_connection_for_test(8);
    let error = purge(&fx.state, &ws, &fx.system, "mail", &token)
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["kind"], "peer_purge_incomplete");
    assert!(crate::peers::purge::slug_tombstone_exists(
        &peers_root(&fx),
        "mail"
    ));
    assert!(!crate::peers::purge::slug_tombstone_is_finalized(
        &peers_root(&fx),
        "mail"
    ));

    // State 2 stays fail-closed while the brief survives but the binding and
    // closed marker were torn away by the partial erase. remove_dir_all order
    // is arbitrary, so normalize the exact residue instead of assuming which
    // authorization leaves the real erase reached first.
    let remove_if_present = |leaf: &str| {
        if let Err(error) = std::fs::remove_file(peer_dir.join(leaf)) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{leaf}");
        }
    };
    remove_if_present("host_binding.json");
    remove_if_present("closed");
    if !peer_dir.join("brief.md").exists() {
        std::fs::write(
            peer_dir.join("brief.md"),
            "You are the Mail app's assistant.",
        )
        .unwrap();
    }
    if !peer_dir.join("originator").exists() {
        std::fs::write(peer_dir.join("originator"), fx.system.0.as_bytes()).unwrap();
    }
    let stale_session = SessionKey(format!("{}#peer-mail", fx.system.base_key()));
    assert!(matches!(
        crate::peers::app_binding::resolve_session_app_binding(&peers_root(&fx), &stale_session),
        crate::peers::app_binding::SessionAppBinding::Refused(_)
    ));

    // State 1: the ordinary retry can no longer resolve or authorize the
    // residue from the staged files. A fresh WS also proves there is no live
    // host route to fall back on. The pre-authorized durable intent must drive
    // the rescan, not the missing task id/brief by themselves.
    remove_if_present("brief.md");
    remove_if_present("originator");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (retry_ws, _retry_rx) = ws_connection_for_test(8);
    let (concurrent_ws, _concurrent_rx) = ws_connection_for_test(8);
    let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            purge(&fx.state, &retry_ws, &fx.system, "mail", &token),
            purge(&fx.state, &concurrent_ws, &fx.system, "mail", &token),
        )
    })
    .await
    .expect("concurrent State1 rescans must not block the broker on closed WS turns");
    for outcome in [&first, &second] {
        match outcome {
            Ok(result) => assert!(
                result["purged"] == true || result["already_purged"] == true,
                "{result}"
            ),
            Err(error) => assert_eq!(
                error.data.as_ref().unwrap()["kind"],
                "peer_purge_in_progress",
                "concurrent retries must coalesce, not both erase: {error:?}"
            ),
        }
    }
    let retry = [&first, &second]
        .into_iter()
        .find_map(|outcome| {
            outcome
                .as_ref()
                .ok()
                .filter(|result| result["purged"] == true)
        })
        .expect("one authorized State1 rescan finishes");
    assert_eq!(retry["purged"], true, "{retry}");
    assert!(!peer_dir.exists());

    let (repeat_ws, _repeat_rx) = ws_connection_for_test(8);
    let repeated = purge(&fx.state, &repeat_ws, &fx.system, "mail", &token)
        .await
        .expect("a completed rescan is idempotent");
    assert_eq!(repeated["already_purged"], true, "{repeated}");
}

#[tokio::test]
async fn should_finish_only_metadata_when_restart_follows_the_token_tombstone() {
    let fx = fixture().await;
    let provisioned = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/acct-1");
    std::fs::create_dir_all(&provisioned).unwrap();
    let prepared = raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "You are the Mail app's assistant.",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/acct-1",
                "cwd": provisioned.to_string_lossy(),
            }),
        ),
        None,
    )
    .await
    .expect("stage the mail peer");
    let token = prepared["host_token"].as_str().unwrap().to_owned();
    let peer_dir = peers_root(&fx).join("mail");
    let binding = crate::peers::app_binding::read_peer_host_binding(&peers_root(&fx), "mail")
        .expect("host binding");
    let intent = crate::peers::purge::PurgeIntent::new(
        "mail".into(),
        Some("Mail".into()),
        fx.system.0.clone(),
        binding.clone(),
        crate::peers::app_binding::context_bindings(&peers_root(&fx), "mail"),
    );
    let purged_at = "2026-11-20T18:00:00Z";
    crate::peers::purge::write_purge_intent(&peers_root(&fx), &intent).unwrap();
    crate::peers::purge::write_slug_tombstone(&peers_root(&fx), "mail", purged_at).unwrap();
    crate::peers::purge::write_token_tombstone(
        &peers_root(&fx),
        &binding.token_sha256,
        &crate::peers::purge::PurgeTombstone {
            slug: "mail".into(),
            name: Some("Mail".into()),
            originator: fx.system.0.clone(),
            memory_namespace: binding.memory_namespace.clone(),
            purged_at: purged_at.into(),
            errors: Vec::new(),
        },
    )
    .unwrap();
    std::fs::remove_dir_all(&peer_dir).unwrap();
    let sentinel = provisioned.join("must-not-be-erased-by-a-metadata-retry");
    std::fs::write(&sentinel, b"metadata only").unwrap();

    // Simulate a restart immediately after the token tombstone became durable
    // but before slug finalization and intent cleanup. The retry must finish
    // only those metadata steps, never repeat the destructive erase.
    let (retry_ws, _retry_rx) = ws_connection_for_test(8);
    let result = purge(&fx.state, &retry_ws, &fx.system, "mail", &token)
        .await
        .expect("the completed purge remains idempotent across restart");
    assert_eq!(result["already_purged"], true, "{result}");
    assert!(crate::peers::purge::slug_tombstone_is_finalized(
        &peers_root(&fx),
        "mail"
    ));
    assert!(!fx.data_dir.join("peer-purges/intents/mail.json").exists());
    assert!(sentinel.exists());
}

#[tokio::test]
async fn should_refuse_an_old_intent_when_the_slug_is_a_new_generation() {
    let fx = fixture().await;
    let provisioned_a = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/generation-a");
    std::fs::create_dir_all(&provisioned_a).unwrap();
    let prepared_a = raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "Generation A",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/generation-a",
                "cwd": provisioned_a.to_string_lossy(),
            }),
        ),
        None,
    )
    .await
    .expect("stage generation A");
    let token_a = prepared_a["host_token"].as_str().unwrap().to_owned();
    let peer_dir = peers_root(&fx).join("mail");
    let binding_a = crate::peers::app_binding::read_peer_host_binding(&peers_root(&fx), "mail")
        .expect("generation A binding");
    let intent_a = crate::peers::purge::PurgeIntent::new(
        "mail".into(),
        Some("Mail".into()),
        fx.system.0.clone(),
        binding_a,
        Vec::new(),
    );
    crate::peers::purge::write_purge_intent(&peers_root(&fx), &intent_a).unwrap();
    crate::peers::purge::write_slug_tombstone(&peers_root(&fx), "mail", "2026-11-21T00:00:00Z")
        .unwrap();
    // A crashed after its residue directory disappeared but before the token
    // tombstone/finalization. The unfinalized slug and old intent survive.
    std::fs::remove_dir_all(&peer_dir).unwrap();

    let provisioned_b = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/generation-b");
    std::fs::create_dir_all(&provisioned_b).unwrap();
    // Bypass the public reservation fence to prove the retry fence remains a
    // second line of defense against a different staged binding.
    let binding_b = crate::peers::app_binding::PeerHostBinding {
        version: 1,
        cwd: provisioned_b,
        memory_namespace: "app/mail/generation-b".into(),
        token_sha256: crate::peers::app_binding::token_digest("generation-b-token"),
    };
    std::fs::create_dir(&peer_dir).unwrap();
    std::fs::write(peer_dir.join("brief.md"), "Generation B").unwrap();
    std::fs::write(peer_dir.join("originator"), fx.system.0.as_bytes()).unwrap();
    crate::peers::app_binding::write_host_binding_in(&peer_dir, &binding_b).unwrap();
    assert!(peer_dir.join("brief.md").exists());

    let (retry_ws, _retry_rx) = ws_connection_for_test(8);
    let error = purge(&fx.state, &retry_ws, &fx.system, "mail", &token_a)
        .await
        .expect_err("generation A's intent must not authorize deleting generation B");
    assert!(
        error.data.as_ref().is_some_and(|data| {
            data["kind"] == "peer_originator_mismatch"
                || data["kind"] == "peer_host_token_mismatch"
                || data["kind"] == "peer_not_found"
        }),
        "{error:?}"
    );
    assert!(peer_dir.join("brief.md").exists());
    assert!(peer_dir.join("host_binding.json").exists());
}

#[tokio::test]
async fn should_refuse_re_staging_while_purge_recovery_is_unfinished() {
    let fx = fixture().await;
    let provisioned_a = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/reservation-a");
    std::fs::create_dir_all(&provisioned_a).unwrap();
    raw_peer_prepare(
        &fx.state,
        &rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "Generation A",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/reservation-a",
                "cwd": provisioned_a.to_string_lossy(),
            }),
        ),
        None,
    )
    .await
    .expect("stage generation A");
    let peer_dir = peers_root(&fx).join("mail");
    let binding_a = crate::peers::app_binding::read_peer_host_binding(&peers_root(&fx), "mail")
        .expect("generation A binding");
    let intent_a = crate::peers::purge::PurgeIntent::new(
        "mail".into(),
        Some("Mail".into()),
        fx.system.0.clone(),
        binding_a,
        Vec::new(),
    );
    crate::peers::purge::write_purge_intent(&peers_root(&fx), &intent_a).unwrap();
    std::fs::remove_dir_all(&peer_dir).unwrap();
    let provisioned_b = dunce::canonicalize(&fx.data_dir)
        .unwrap()
        .join(crate::runtime::memory_namespace::APP_WORKSPACES_DIR)
        .join("app/mail/reservation-b");
    std::fs::create_dir_all(&provisioned_b).unwrap();
    let prepare_b = || {
        rpc(
            APPUI_METHOD_PEER_PREPARE,
            json!({
                "brief": "Generation B",
                "names": ["Mail"],
                "session_id": fx.system,
                "memory_namespace": "app/mail/reservation-b",
                "cwd": provisioned_b.to_string_lossy(),
            }),
        )
    };

    raw_peer_prepare(&fx.state, &prepare_b(), None)
        .await
        .expect_err("a live intent must block a new generation even before the slug tombstone");
    assert!(!peer_dir.exists());
    crate::peers::purge::write_slug_tombstone(&peers_root(&fx), "mail", "2026-11-21T00:00:00Z")
        .unwrap();
    raw_peer_prepare(&fx.state, &prepare_b(), None)
        .await
        .expect_err("an unfinalized slug must block a new generation");
    assert!(!peer_dir.exists());

    crate::peers::purge::finalize_slug_tombstone(&peers_root(&fx), "mail", "2026-11-21T00:01:00Z")
        .unwrap();
    crate::peers::purge::remove_purge_intent(&peers_root(&fx), "mail").unwrap();
    raw_peer_prepare(&fx.state, &prepare_b(), None)
        .await
        .expect("a finalized purge with no live intent permits a new generation");
    assert!(peer_dir.join("brief.md").exists());
}

// ---------------------------------------------------------------------------
// UPCR-2026-034 `read_parent`: a request context's read-only view of its
// peer's folder (#2603).
// ---------------------------------------------------------------------------

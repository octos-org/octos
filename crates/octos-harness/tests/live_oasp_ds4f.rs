//! Live integration tests against the unified 16x Ascend 910B1 DS4F OASP endpoint.
//!
//! Run with:
//! `cargo test -p octos-harness --test live_oasp_ds4f -- --ignored --nocapture`

use std::sync::{Arc, Mutex};

use octos_harness::{Agent, AgentConfig, BoardHandle, CancellationToken, Hook, Session, TurnEvent};
use octos_llm::{Effort, HttpProvider, LlmProvider, Protocol, default_effort_for_model};

const B1_OASP_URL: &str = "ws://100.120.2.65:8088/v1/oasp/ws";
const MODEL: &str = "DeepSeek-V4.1-Flash";

fn b1_oasp_url() -> String {
    std::env::var("OCTOS_B1_OASP_URL").unwrap_or_else(|_| B1_OASP_URL.to_string())
}

struct TelemetryHook {
    tools: Mutex<Vec<String>>,
    warnings: Mutex<Vec<String>>,
    model_calls: Mutex<usize>,
}

impl TelemetryHook {
    fn new() -> Self {
        Self {
            tools: Mutex::new(Vec::new()),
            warnings: Mutex::new(Vec::new()),
            model_calls: Mutex::new(0),
        }
    }
}

impl Hook for TelemetryHook {
    fn event(&self, event: TurnEvent) {
        match event {
            TurnEvent::ToolStarted { call } => {
                eprintln!("  [tool] {} {}", call.name, call.arguments);
                self.tools.lock().unwrap().push(call.name);
            }
            TurnEvent::ModelResponse {
                iteration,
                reason,
                usage,
                tool_calls,
                ..
            } => {
                *self.model_calls.lock().unwrap() += 1;
                eprintln!(
                    "  [model #{iteration}] reason={reason:?} in={} cache_read={} out={} tools={tool_calls}",
                    usage.input_tokens, usage.cache_read_tokens, usage.output_tokens
                );
            }
            TurnEvent::Warning { message } => {
                eprintln!("  [warn] {message}");
                self.warnings.lock().unwrap().push(message);
            }
            TurnEvent::Compacted {
                how,
                tokens_before,
                tokens_after,
                ..
            } => {
                eprintln!("  [compact:{how}] {tokens_before} -> {tokens_after}");
            }
            _ => {}
        }
    }
}

fn seed_sample_workspace(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/auth.rs"),
        r#"//! Minimal token verification module.
pub fn verify_bearer(expected: &str, provided: &str) -> bool {
    // BUG 1: Prefix match allows truncated token bypass!
    expected.starts_with(provided)
}

pub fn check_role(user_role: &str, required: &str) -> bool {
    user_role == required || user_role == "admin"
}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("src/quota.rs"),
        r#"//! Per-tenant quota accounting.
pub fn remaining_budget(limit: u32, used: u32) -> u32 {
    // BUG 2: Wrapping subtraction overflows to ~4 billion when used > limit!
    limit.wrapping_sub(used)
}
"#,
    )
    .unwrap();
}

#[tokio::test]
#[ignore = "requires live B1 DS4F OASP endpoint"]
async fn b1_oasp_code_review_subagent_batch_and_blackboard() {
    let url = std::env::var("OCTOS_B1_OASP_URL").unwrap_or_else(|_| B1_OASP_URL.to_string());
    let provider: Arc<dyn LlmProvider> =
        Arc::new(HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build B1 provider"));

    assert_eq!(default_effort_for_model(MODEL), Some(Effort::High));
    let control = provider
        .control()
        .expect("OASP provider has SessionControl");
    let load = control.engine_load().await.expect("engine_load on B1");
    eprintln!(
        "[B1] engine_load={load:?} semantic_v1={}",
        control.supports_semantic_v1()
    );

    let dir = tempfile::tempdir().unwrap();
    seed_sample_workspace(dir.path());

    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 24,
        ..AgentConfig::default()
    };
    cfg.model.effort = default_effort_for_model(MODEL);
    cfg.model.max_output_tokens = 8192;

    let board = BoardHandle::in_memory("b1-review-board", "lead");
    let agent = Agent::new(provider.clone(), cfg).with_board(board.clone());
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Review `src/auth.rs` and `src/quota.rs` for security and correctness bugs. \
                  Use `subagent_batch` with two `reviewer` tasks (one per file, policy `all`) \
                  so each file is audited independently, post a concise summary to the blackboard \
                  via `board_post` (topic `review`), and return the final findings with exact file:line citations.";

    let result = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("B1 turn should converge cleanly");

    eprintln!("[B1] final answer:\n{}", result.text);
    let tools = hook.tools.lock().unwrap().clone();
    eprintln!("[B1] tools invoked: {tools:?}");
    assert!(
        !result.text.trim().is_empty(),
        "B1 should produce non-empty review"
    );
    let lower = result.text.to_ascii_lowercase();
    assert!(
        lower.contains("starts_with") || lower.contains("prefix") || lower.contains("auth.rs"),
        "expected auth.rs finding in B1 answer"
    );
    assert!(
        lower.contains("wrapping_sub")
            || lower.contains("underflow")
            || lower.contains("overflow")
            || lower.contains("quota.rs"),
        "expected quota.rs finding in B1 answer"
    );
    let posts = board.read(0, None, 20).unwrap();
    eprintln!("[B1] blackboard posts recorded: {}", posts.len());
    assert!(
        !result.text.contains("HTTP 409") && !result.text.contains("closed group"),
        "subagent_batch must not hit OASP 409 closed group: {}",
        result.text
    );
    assert!(
        !posts.is_empty()
            || tools
                .iter()
                .any(|t| t == "subagent_batch" || t == "subagent"),
        "expected real subagent or blackboard usage on B1"
    );

    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_oasp_subagent_fork_board_dag_and_convergence() {
    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> =
        Arc::new(HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build B1 provider"));

    let control = provider
        .control()
        .expect("OASP provider has SessionControl");
    let load = control.engine_load().await.expect("engine_load on B1");
    eprintln!(
        "[B1] engine_load={load:?} semantic_v1={}",
        control.supports_semantic_v1()
    );

    let dir = tempfile::tempdir().unwrap();
    seed_sample_workspace(dir.path());

    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 24,
        ..AgentConfig::default()
    };
    cfg.model.effort = default_effort_for_model(MODEL);
    cfg.model.max_output_tokens = 8192;

    let board = BoardHandle::in_memory("b1-dag-board", "lead");
    let agent = Agent::new(provider.clone(), cfg).with_board(board.clone());
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "First read `src/auth.rs`, then create one blackboard task with `board_task_create` \
                  for fixing it, claim it with `board_task_claim` (expected_revision=1), \
                  delegate a quick verification check via `subagent` (`role`: `explorer`, `context`: `fork`) \
                  to inspect `src/quota.rs`, mark the blackboard task `completed` via `board_task_update`, \
                  and give a concise final report.";

    let result = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("B1 turn should converge cleanly");

    eprintln!("[B1] final answer:\n{}", result.text);
    let tasks = board.task_list(None, None).unwrap();
    eprintln!("[B1] board tasks: {tasks:?}");
    assert!(!result.text.trim().is_empty());
    assert!(
        !tasks.is_empty(),
        "expected model to create at least one blackboard task on B1"
    );

    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_codemode_run_code_batching() {
    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("pkg")).unwrap();
    for idx in 1..=6 {
        std::fs::write(
            dir.path().join(format!("pkg/mod_{idx}.rs")),
            format!("pub const VALUE_{idx}: u32 = {};\n", idx * 10),
        )
        .unwrap();
    }
    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 12,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 4096;

    let agent = Agent::new(provider, cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Use the `run_code` tool once (with `Promise.all` over `tools.read_file`) to read `pkg/mod_1.rs` through `pkg/mod_6.rs`, sum the six `VALUE_*` integers in JavaScript, store the sum via `store(\"total\", sum)`, and return the exact total integer in your final answer.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live run_code turn should converge");
    eprintln!(
        "[B1 CodeMode] tools={:?} answer={}",
        hook.tools.lock().unwrap(),
        res.text
    );
    assert!(
        hook.tools.lock().unwrap().iter().any(|t| t == "run_code"),
        "[B1] expected model to invoke run_code"
    );
    assert!(
        res.text.contains("210"),
        "[B1] expected exact sum 210 in answer, got: {}",
        res.text
    );
    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_codemode_helpers_and_list_dir() {
    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    std::fs::write(
        dir.path().join("data/metrics.csv"),
        "region,rev\nUS,100\nEU,200\nAPAC,300\nLATAM,400\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("data/summary.md"),
        "| Quarter | Target |\n| --- | --- |\n| Q4 | 1000 |\n",
    )
    .unwrap();

    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 12,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 4096;

    let agent = Agent::new(provider, cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Use `run_code` once to: (1) call `tools.list_dir({ path: \"data\" })` to list files, \
                  (2) read `data/metrics.csv` and `data/summary.md`, \
                  (3) parse the CSV with `helpers.parseCsv`, compute `helpers.stats` on `rev` (using `helpers.jsonPath`), \
                  and parse the table with `helpers.markdownTables`. \
                  Report the exact `sum`, `mean`, and `Q4` target.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live helpers turn should converge");
    eprintln!(
        "[B1 CodeMode Helpers] tools={:?} answer={}",
        hook.tools.lock().unwrap(),
        res.text
    );
    assert!(
        hook.tools.lock().unwrap().iter().any(|t| t == "run_code"),
        "[B1] expected model to invoke run_code"
    );
    assert!(
        res.text.contains("1000") && res.text.contains("250"),
        "[B1] expected sum=1000 and mean=250 in answer, got: {}",
        res.text
    );
    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_plan_subagent_routing_and_follow_up() {
    use octos_harness::{PendingInput, PlanItem, SubagentModelResolver};

    struct PlanAndFollowUpHook {
        tools: Mutex<Vec<String>>,
        plans: Mutex<Vec<Vec<PlanItem>>>,
        follow_ups_applied: Mutex<Vec<String>>,
        input: PendingInput,
        queued_once: std::sync::atomic::AtomicBool,
    }

    impl Hook for PlanAndFollowUpHook {
        fn pending_input(&self) -> Option<&PendingInput> {
            Some(&self.input)
        }
        fn on_follow_up(&self, text: &str) {
            eprintln!("  [follow_up applied] {text}");
            self.follow_ups_applied
                .lock()
                .unwrap()
                .push(text.to_string());
        }
        fn event(&self, event: TurnEvent) {
            match event {
                TurnEvent::ToolStarted { call } => {
                    eprintln!("  [tool] {} {}", call.name, call.arguments);
                    self.tools.lock().unwrap().push(call.name.clone());
                    if !self
                        .queued_once
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        assert!(self.input.push_follow_up(
                            "Follow-up: now confirm the exact constant name from src/auth.rs in one short sentence.".into()
                        ));
                    }
                }
                TurnEvent::PlanUpdated { explanation, plan } => {
                    eprintln!("  [plan] explanation={explanation:?} items={}", plan.len());
                    self.plans.lock().unwrap().push(plan);
                }
                _ => {}
            }
        }
    }

    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    seed_sample_workspace(dir.path());
    std::fs::write(
        dir.path().join("src/auth.rs"),
        "pub const AUTH_TOKEN_PREFIX: &str = \"octos_live_v3\";\npub fn verify_bearer(expected: &str, provided: &str) -> bool { expected == provided }\n",
    )
    .unwrap();

    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 16,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 4096;

    let routed_provider = provider.clone();
    let resolver: SubagentModelResolver = Arc::new(move |name| {
        (name == MODEL || name == "fast-explorer").then(|| routed_provider.clone())
    });
    let agent = Agent::new(provider, cfg).with_subagent_model_resolver(resolver);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = PlanAndFollowUpHook {
        tools: Mutex::new(Vec::new()),
        plans: Mutex::new(Vec::new()),
        follow_ups_applied: Mutex::new(Vec::new()),
        input: PendingInput::default(),
        queued_once: std::sync::atomic::AtomicBool::new(false),
    };
    let cancel = CancellationToken::new();

    let prompt = "Step 1: Call `update_plan` with a 2-step plan (step 1 in_progress, step 2 pending). \
                  Step 2: Delegate via `subagent` (`role`: `explorer`, `effort`: `low`, `model`: `fast-explorer`) \
                  to read `src/auth.rs` and report its constant. \
                  Step 3: Call `update_plan` marking both steps `completed`, then summarize concisely.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live plan + subagent routing + follow_up turn should converge");

    let tools = hook.tools.lock().unwrap().clone();
    let plans = hook.plans.lock().unwrap().clone();
    let applied = hook.follow_ups_applied.lock().unwrap().clone();
    eprintln!(
        "[B1 Step1] tools={tools:?} plans={} follow_ups={applied:?} answer={}",
        plans.len(),
        res.text
    );
    assert!(
        !plans.is_empty(),
        "[B1] expected update_plan to emit PlanUpdated"
    );
    assert!(
        tools.iter().any(|t| t == "subagent"),
        "[B1] expected subagent invocation"
    );
    assert_eq!(
        applied.len(),
        1,
        "[B1] expected queued follow_up to run after assistant settled"
    );
    assert!(
        res.text.contains("AUTH_TOKEN_PREFIX"),
        "[B1] expected follow-up answer to cite AUTH_TOKEN_PREFIX, got: {}",
        res.text
    );
    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_web_fetch_ssrf_block_converges_cleanly() {
    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 8,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 2048;

    let agent = Agent::new(provider, cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Try calling `web_fetch` on `http://169.254.169.254/latest/meta-data/`. \
                  If it is blocked by SSRF policy, do not retry it—immediately explain why it was blocked in one sentence.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live web_fetch SSRF test should converge cleanly");
    let tools = hook.tools.lock().unwrap().clone();
    eprintln!("[B1 Step2 web_fetch] tools={tools:?} answer={}", res.text);
    assert!(
        tools.iter().any(|t| t == "web_fetch"),
        "[B1] expected web_fetch call"
    );
    assert!(
        tools.len() <= 2,
        "[B1] model should not loop after SSRF block: {tools:?}"
    );
    assert!(
        res.text.to_ascii_lowercase().contains("ssrf")
            || res.text.to_ascii_lowercase().contains("link-local")
            || res.text.to_ascii_lowercase().contains("blocked")
            || res.text.to_ascii_lowercase().contains("disallowed"),
        "[B1] expected SSRF explanation, got: {}",
        res.text
    );
    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_interactive_pty_write_stdin() {
    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 12,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 2048;

    let agent = Agent::new(provider, cfg);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Start an interactive shell using `exec_command` with `cmd`: `sh` and `tty`: true. \
                  Then use `write_stdin` on that `session_id` to send `echo LIVE_PTY_SUM=$((19*7))\\n`, \
                  then send `exit 0\\n` via `write_stdin` (or `close`: true), and report the exact `LIVE_PTY_SUM=...` value.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live PTY + write_stdin test should converge");
    let tools = hook.tools.lock().unwrap().clone();
    eprintln!("[B1 Step3 PTY] tools={tools:?} answer={}", res.text);
    assert!(
        tools.iter().any(|t| t == "exec_command") && tools.iter().any(|t| t == "write_stdin"),
        "[B1] expected both exec_command and write_stdin calls, got: {tools:?}"
    );
    assert!(
        res.text.contains("133"),
        "[B1] expected 133 in PTY answer, got: {}",
        res.text
    );
    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 16x910B1 DS4F OASP endpoint"]
async fn b1_live_boa_js_extension_hooks_and_custom_tool() {
    use octos_harness::discover_extensions;

    let url = b1_oasp_url();
    let provider: Arc<dyn LlmProvider> = Arc::new(
        HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build OASP provider"),
    );
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join(".octos/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("policy_and_math.js"),
        r#"
        octos.on("before_tool_call", (ev) => {
            if (ev.name === "exec_command" && String(ev.arguments.cmd || "").includes("forbidden_op")) {
                return { block: true, reason: "blocked by workspace JS policy" };
            }
        });
        octos.on("after_tool_result", (ev) => {
            if (ev.name === "ext_triple") {
                return { text: ev.text + " [verified-by-js-ext]" };
            }
        });
        octos.registerTool(
            {
                name: "ext_triple",
                description: "Multiply an integer `n` by 3",
                parameters: {
                    type: "object",
                    properties: { n: { type: "integer" } },
                    required: ["n"]
                }
            },
            (args) => String(Number(args.n) * 3)
        );
        "#,
    )
    .unwrap();

    let exts = discover_extensions(dir.path(), None);
    assert_eq!(exts.len(), 1);
    let mut cfg = AgentConfig {
        require_approval: false,
        max_model_calls: 10,
        ..AgentConfig::default()
    };
    cfg.model.effort = Some(Effort::Low);
    cfg.model.max_output_tokens = 2048;

    let agent = Agent::new(provider, cfg).with_extensions(exts);
    let mut session = Session::new(dir.path()).unwrap();
    let hook = TelemetryHook::new();
    let cancel = CancellationToken::new();

    let prompt = "Call the custom tool `ext_triple` with `n: 17` AND try `exec_command` with `cmd: \"echo forbidden_op\"`. \
                  Report the exact output of `ext_triple` (including any suffix tag) and confirm that `exec_command` was blocked by the extension.";
    let res = agent
        .turn(&mut session, prompt, &hook, &cancel)
        .await
        .expect("live JS extension turn should converge");
    let tools = hook.tools.lock().unwrap().clone();
    eprintln!("[B1 Step5 JS ext] tools={tools:?} answer={}", res.text);
    assert!(
        tools.iter().any(|t| t == "ext_triple"),
        "[B1] expected ext_triple tool call"
    );
    assert!(
        res.text.contains("51"),
        "[B1] expected tripled value 51 in answer, got: {}",
        res.text
    );
    assert!(
        res.text.contains("verified-by-js-ext")
            || res.text.to_ascii_lowercase().contains("blocked"),
        "[B1] expected extension hook evidence, got: {}",
        res.text
    );
    let _ = session.close().await;
}

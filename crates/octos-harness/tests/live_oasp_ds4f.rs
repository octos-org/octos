//! Live integration tests against Ascend 910B1 and 910B2 DS4F OASP endpoints.
//!
//! Run with:
//! `cargo test -p octos-harness --test live_oasp_ds4f -- --ignored --nocapture`

use std::sync::{Arc, Mutex};

use octos_harness::{Agent, AgentConfig, BoardHandle, CancellationToken, Hook, Session, TurnEvent};
use octos_llm::{Effort, HttpProvider, LlmProvider, Protocol, default_effort_for_model};

const B1_OASP_URL: &str = "ws://100.120.2.65:8088/v1/oasp/ws";
const B2_OASP_URL: &str = "ws://100.119.99.27:8088/v1/oasp/ws";
const MODEL: &str = "DeepSeek-V4.1-Flash";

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
#[ignore = "requires live B2 DS4F OASP endpoint"]
async fn b2_oasp_subagent_fork_board_dag_and_convergence() {
    let url = std::env::var("OCTOS_B2_OASP_URL").unwrap_or_else(|_| B2_OASP_URL.to_string());
    let provider: Arc<dyn LlmProvider> =
        Arc::new(HttpProvider::new(Protocol::Oasp, &url, None, MODEL).expect("build B2 provider"));

    let control = provider
        .control()
        .expect("OASP provider has SessionControl");
    let load = control.engine_load().await.expect("engine_load on B2");
    eprintln!(
        "[B2] engine_load={load:?} semantic_v1={}",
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

    let board = BoardHandle::in_memory("b2-dag-board", "lead");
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
        .expect("B2 turn should converge cleanly");

    eprintln!("[B2] final answer:\n{}", result.text);
    let tasks = board.task_list(None, None).unwrap();
    eprintln!("[B2] board tasks: {tasks:?}");
    assert!(!result.text.trim().is_empty());
    assert!(
        !tasks.is_empty(),
        "expected model to create at least one blackboard task on B2"
    );

    let _ = session.close().await;
}

#[tokio::test]
#[ignore = "requires live B1 and B2 DS4F OASP endpoints"]
async fn b1_and_b2_live_codemode_run_code_batching() {
    for (label, default_url, env_key) in [
        ("B1", B1_OASP_URL, "OCTOS_B1_OASP_URL"),
        ("B2", B2_OASP_URL, "OCTOS_B2_OASP_URL"),
    ] {
        let url = std::env::var(env_key).unwrap_or_else(|_| default_url.to_string());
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
            "[{label} CodeMode] tools={:?} answer={}",
            hook.tools.lock().unwrap(),
            res.text
        );
        assert!(
            hook.tools.lock().unwrap().iter().any(|t| t == "run_code"),
            "[{label}] expected model to invoke run_code"
        );
        assert!(
            res.text.contains("210"),
            "[{label}] expected exact sum 210 in answer, got: {}",
            res.text
        );
        let _ = session.close().await;
    }
}

//! Unit tests for the `boa_engine` CodeMode `run_code` sandbox.

use std::sync::{Arc, Mutex};

use octos_kernel::Tools;
use octos_llm::{Block, ToolCall};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::board::BoardHandle;
use crate::codemode::{CodeModeStore, CodeModeTool};
use crate::context_aging::FileTracker;
use crate::exec::Commands;
use crate::workspace::Workspace;

fn make_tool<'a>(
    ws: &'a Workspace,
    cmds: &'a Commands,
    store: Arc<CodeModeStore>,
    tracker: Arc<Mutex<FileTracker>>,
    board: Option<&'a BoardHandle>,
) -> CodeModeTool<'a> {
    let allowed_tools = CodeModeTool::resolve_allowed(None, board.is_some(), false);
    CodeModeTool {
        workspace: ws,
        commands: cmds,
        sandbox: true,
        unrestricted_host: false,
        file_tracker: tracker,
        store,
        board,
        memory: None,
        allowed_tools,
    }
}

fn call_js(code: &str, timeout_secs: Option<u64>) -> ToolCall {
    let mut args = json!({ "code": code });
    if let Some(t) = timeout_secs {
        args["timeout_secs"] = json!(t);
    }
    ToolCall {
        id: "cm_test".into(),
        name: "run_code".into(),
        arguments: args,
        invalid_arguments: false,
        signature: None,
    }
}

fn parse_text(out: &octos_kernel::Output) -> Value {
    let text = match &out.content[0] {
        Block::Text { text } => text,
        _ => panic!("expected text block"),
    };
    serde_json::from_str(text).expect("expected valid JSON output")
}

#[tokio::test]
async fn run_code_batches_parallel_reads_persists_store_and_updates_file_tracker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "alpha\nTODO: fix a\n").unwrap();
    std::fs::write(dir.path().join("b.txt"), "beta\nTODO: fix b\n").unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let cmds = Commands::default();
    let store = Arc::new(CodeModeStore::default());
    let tracker = Arc::new(Mutex::new(FileTracker::default()));
    let board = BoardHandle::in_memory("cm-board", "lead");
    board.post("notes", "Board item 1", &[], None).unwrap();

    let tool = make_tool(&ws, &cmds, store.clone(), tracker.clone(), Some(&board));
    let cancel = CancellationToken::new();

    let out = tool
        .run(
            &call_js(
                r#"
                const results = await Promise.allSettled([
                    tools.read_file({ path: "a.txt" }),
                    tools.read_file({ path: "b.txt" }),
                    tools.search({ pattern: "TODO" }),
                    tools.board_read({ since_seq: 0 }),
                ]);
                const summary = {
                    count: results.length,
                    all_ok: results.every(r => r.status === "fulfilled" && r.value.ok),
                    has_alpha: results[0].value.text.includes("alpha"),
                    has_beta: results[1].value.text.includes("beta"),
                    board_posts: results[3].value.json.posts.length,
                };
                store("audit_summary", summary);
                console.log("batched", summary.count, "calls");
                return summary;
                "#,
                None,
            ),
            &cancel,
        )
        .await;
    assert!(!out.is_error, "run_code failed: {:?}", out.content);
    let parsed = parse_text(&out);
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["subcalls_used"], 4);
    assert_eq!(parsed["result"]["all_ok"], true);
    assert_eq!(parsed["result"]["has_alpha"], true);
    assert_eq!(parsed["result"]["has_beta"], true);
    assert_eq!(parsed["result"]["board_posts"], 1);
    assert_eq!(parsed["logs"][0], "batched 4 calls");

    // Second invocation loads the persisted value from session store.
    let out2 = tool
        .run(
            &call_js(
                r#"
                return { keys: store_keys(), loaded: load("audit_summary") };
                "#,
                None,
            ),
            &cancel,
        )
        .await;
    assert!(!out2.is_error);
    let parsed2 = parse_text(&out2);
    assert_eq!(parsed2["result"]["keys"], json!(["audit_summary"]));
    assert_eq!(parsed2["result"]["loaded"]["board_posts"], 1);

    // Nested read_file paths were recorded into `<read-files>` anti-amnesia ledger!
    let tags = tracker.lock().unwrap().render_tags();
    assert!(tags.contains("a.txt"), "expected a.txt in {tags}");
    assert!(tags.contains("b.txt"), "expected b.txt in {tags}");
}

#[tokio::test]
async fn run_code_enforces_sandbox_hermeticity_loop_limit_and_subcall_cap() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x.txt"), "x").unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let cmds = Commands::default();
    let store = Arc::new(CodeModeStore::default());
    let tracker = Arc::new(Mutex::new(FileTracker::default()));
    let tool = make_tool(&ws, &cmds, store, tracker, None);
    let cancel = CancellationToken::new();

    // 1. Hermeticity: no fetch, process, require, eval, Function, or exec_command.
    let out = tool
        .run(
            &call_js(
                r#"
                return {
                    has_fetch: typeof fetch !== "undefined",
                    has_process: typeof process !== "undefined",
                    has_require: typeof require !== "undefined",
                    has_eval: typeof eval !== "undefined",
                    has_function: typeof Function !== "undefined",
                    has_exec: typeof tools.exec_command !== "undefined",
                    has_write: typeof tools.write_file !== "undefined",
                    has_run_code: typeof tools.run_code !== "undefined",
                };
                "#,
                Some(5),
            ),
            &cancel,
        )
        .await;
    assert!(!out.is_error);
    let parsed = parse_text(&out);
    for key in [
        "has_fetch",
        "has_process",
        "has_require",
        "has_eval",
        "has_function",
        "has_exec",
        "has_write",
        "has_run_code",
    ] {
        assert_eq!(parsed["result"][key], false, "{key} must be false");
    }

    // 2. Infinite loop aborted immediately by Boa loop_iteration_limit.
    let inf = tool
        .run(&call_js("while (true) {}", Some(5)), &cancel)
        .await;
    assert!(inf.is_error, "infinite loop must fail");
    let inf_json = parse_text(&inf);
    assert_eq!(inf_json["ok"], false);

    // 3. Exceeding MAX_SUBCALLS (64) fails cleanly.
    let cap_out = tool
        .run(
            &call_js(
                r#"
                for (let i = 0; i < 70; i++) {
                    await tools.read_file({ path: "x.txt" });
                }
                return "should not reach";
                "#,
                Some(10),
            ),
            &cancel,
        )
        .await;
    assert!(cap_out.is_error);
    let cap_json = parse_text(&cap_out);
    assert!(
        cap_json["error"]
            .as_str()
            .unwrap_or("")
            .contains("maximum of 64")
    );

    // 4. Oversized store value (> 256 KiB) rejected.
    let big = tool
        .run(
            &call_js(
                r#"
                store("huge", "aaaaaaaaaa".repeat(30 * 1024));
                return "ok";
                "#,
                Some(5),
            ),
            &cancel,
        )
        .await;
    assert!(big.is_error);
    let big_json = parse_text(&big);
    assert!(big_json["error"].as_str().unwrap_or("").contains("limit"));
}

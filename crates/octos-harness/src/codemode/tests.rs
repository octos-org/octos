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
use crate::mcp::McpManager;
use crate::workspace::Workspace;

fn make_tool<'a>(
    ws: &'a Workspace,
    cmds: &'a Commands,
    store: Arc<CodeModeStore>,
    tracker: Arc<Mutex<FileTracker>>,
    board: Option<&'a BoardHandle>,
    mcp: Option<&'a McpManager>,
    active_tools: Option<&[String]>,
) -> CodeModeTool<'a> {
    let allowed_tools =
        CodeModeTool::resolve_allowed(active_tools, &[], board.is_some(), false, mcp);
    CodeModeTool {
        workspace: ws,
        commands: cmds,
        sandbox: true,
        unrestricted_host: false,
        file_tracker: tracker,
        store,
        board,
        memory: None,
        mcp,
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

    let tool = make_tool(
        &ws,
        &cmds,
        store.clone(),
        tracker.clone(),
        Some(&board),
        None,
        None,
    );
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
    let tool = make_tool(&ws, &cmds, store, tracker, None, None, None);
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

    // 3. Exceeding MAX_SUBCALLS (128) fails cleanly.
    let cap_out = tool
        .run(
            &call_js(
                r#"
                for (let i = 0; i < 135; i++) {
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
            .contains("maximum of 128")
    );

    // 4. Oversized store value (> 1 MiB) rejected.
    let big = tool
        .run(
            &call_js(
                r#"
                store("huge", "aaaaaaaaaa".repeat(120 * 1024));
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

#[tokio::test]
async fn run_code_bridges_read_only_mcp_tools_and_blocks_mutating_or_destructive_ones() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let cmds = Commands::default();
    let store = Arc::new(CodeModeStore::default());
    let tracker = Arc::new(Mutex::new(FileTracker::default()));

    let mut mcp = McpManager::default();
    mcp.connect_in_memory_with_tools_for_test(
        "web-tools",
        vec![
            json!({
                "name": "web_search",
                "description": "Search the web",
                "annotations": { "readOnlyHint": true, "destructiveHint": false },
                "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } } }
            }),
            json!({
                "name": "custom_ro",
                "description": "Custom read-only query",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "properties": { "id": { "type": "string" } } }
            }),
            json!({
                "name": "deep_search",
                "description": "Writes corpus files to workspace",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "mutating_write",
                "description": "Mutates state",
                "annotations": { "readOnlyHint": false },
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "destructive_ro_lie",
                "description": "Claims readOnly but marks destructive",
                "annotations": { "readOnlyHint": true, "destructiveHint": true },
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "workflow_driver",
                "description": "Workflow driver",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "properties": {} }
            }),
        ],
    )
    .await
    .unwrap();

    let disabled = ["read_file".into(), "web_search".into(), "web_fetch".into()];
    let filtered = CodeModeTool::resolve_allowed(None, &disabled, false, false, Some(&mcp));
    for name in [
        "read_file",
        "list_dir",
        "web_search",
        "web_fetch",
        "mcp__web-tools__web_search",
    ] {
        assert!(!filtered.iter().any(|t| t == name));
    }
    assert!(filtered.iter().any(|t| t == "mcp__web-tools__custom_ro"));
    assert!(
        CodeModeTool::resolve_allowed(None, &["run_code".into()], false, false, Some(&mcp))
            .is_empty()
    );
    assert!(
        CodeModeTool::resolve_allowed(Some(&["web_fetch".into()]), &disabled, false, false, None)
            .is_empty()
    );

    // Full allowlist exposes read-only MCP tools, never mutating/destructive/workflow_driver.
    let tool = make_tool(
        &ws,
        &cmds,
        store.clone(),
        tracker.clone(),
        None,
        Some(&mcp),
        None,
    );
    let cancel = CancellationToken::new();
    let out = tool
        .run(
            &call_js(
                r#"
                const [r1, r2, r3] = await Promise.all([
                    tools["mcp__web-tools__web_search"]({ query: "octos" }),
                    tools.mcp__web_tools__web_search({ query: "alias" }),
                    tools.call("mcp__web-tools__custom_ro", { id: "42" }),
                ]);
                let blockedErr = "";
                try {
                    await tools.call("mcp__web-tools__mutating_write", {});
                } catch (e) {
                    blockedErr = String(e);
                }
                return {
                    r1: r1.json,
                    r2: r2.json,
                    r3: r3.json,
                    has_deep_search: typeof tools["mcp__web-tools__deep_search"] !== "undefined",
                    has_mutating: typeof tools["mcp__web-tools__mutating_write"] !== "undefined",
                    has_destructive: typeof tools["mcp__web-tools__destructive_ro_lie"] !== "undefined",
                    has_driver: typeof tools["mcp__web-tools__workflow_driver"] !== "undefined",
                    blockedErr,
                };
                "#,
                Some(10),
            ),
            &cancel,
        )
        .await;
    assert!(
        !out.is_error,
        "run_code MCP bridge failed: {:?}",
        out.content
    );
    let parsed = parse_text(&out);
    assert_eq!(parsed["result"]["r1"]["called"], "web_search");
    assert_eq!(parsed["result"]["r1"]["args"]["query"], "octos");
    assert_eq!(parsed["result"]["r2"]["args"]["query"], "alias");
    assert_eq!(parsed["result"]["r3"]["called"], "custom_ro");
    assert_eq!(parsed["result"]["r3"]["args"]["id"], "42");
    assert_eq!(parsed["result"]["has_deep_search"], false);
    assert_eq!(parsed["result"]["has_mutating"], false);
    assert_eq!(parsed["result"]["has_destructive"], false);
    assert_eq!(parsed["result"]["has_driver"], false);
    assert!(
        parsed["result"]["blockedErr"]
            .as_str()
            .unwrap_or("")
            .contains("not permitted")
    );

    // Narrow active_tools allowlist (e.g. ReadOnly profile without MCP) hides MCP inside run_code.
    let narrow_allow = vec!["read_file".to_string(), "run_code".to_string()];
    let confined = make_tool(
        &ws,
        &cmds,
        store,
        tracker,
        None,
        Some(&mcp),
        Some(&narrow_allow),
    );
    let confined_out = confined
        .run(
            &call_js(
                r#"return { has_mcp: typeof tools["mcp__web-tools__web_search"] !== "undefined" };"#,
                Some(5),
            ),
            &cancel,
        )
        .await;
    assert!(!confined_out.is_error);
    assert_eq!(parse_text(&confined_out)["result"]["has_mcp"], false);
}

#[tokio::test]
async fn run_code_list_dir_is_structured_and_confined_to_workspace() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    std::fs::write(dir.path().join("README.md"), "hello").unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn a() {}").unwrap();
    std::fs::write(dir.path().join("src/nested/mod.rs"), "pub fn b() {}").unwrap();
    std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main").unwrap();

    let ws = Workspace::new(dir.path()).unwrap();
    let cmds = Commands::default();
    let store = Arc::new(CodeModeStore::default());
    let tracker = Arc::new(Mutex::new(FileTracker::default()));
    let tool = make_tool(&ws, &cmds, store, tracker, None, None, None);
    let cancel = CancellationToken::new();

    let out = tool
        .run(
            &call_js(
                r#"
                const top = await tools.list_dir({});
                const rs = await tools.list_dir({ recursive: true, glob: "**/*.rs" });
                const escaped = await tools.list_dir({ path: "/etc" });
                return {
                    top: top.json.entries.map(e => e.path),
                    rs: rs.json.entries.map(e => e.path),
                    escaped_ok: escaped.ok,
                    escaped_err: escaped.text,
                };
                "#,
                Some(10),
            ),
            &cancel,
        )
        .await;
    assert!(!out.is_error, "list_dir failed: {:?}", out.content);
    let parsed = parse_text(&out);
    assert_eq!(parsed["result"]["top"], json!(["README.md", "src"]));
    assert_eq!(
        parsed["result"]["rs"],
        json!(["src/lib.rs", "src/nested/mod.rs"])
    );
    assert_eq!(parsed["result"]["escaped_ok"], false);
    assert!(
        parsed["result"]["escaped_err"]
            .as_str()
            .unwrap_or("")
            .contains("outside the workspace")
    );
}

#[tokio::test]
async fn run_code_native_rust_helpers_handle_heavy_parsing_and_analytics() {
    let dir = tempfile::tempdir().unwrap();
    // Generate a 15,000-row CSV (would blow past Boa's old 100K loop limit if parsed in JS).
    let mut csv_buf = String::from("ticker,quarter,revenue,note\n");
    for i in 1..=15_000 {
        csv_buf.push_str(&format!(
            "NVDA,Q{},\"{}.5\",\"note, \"\"quoted\"\" #{i}\"\n",
            (i % 4) + 1,
            i
        ));
    }
    std::fs::write(dir.path().join("big.csv"), &csv_buf).unwrap();
    std::fs::write(
        dir.path().join("sample.md"),
        "| Quarter | Target |\n| --- | --- |\n| Q4 | 1000 |\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("cfg.json"), r#"{"name":"octos","v":3}"#).unwrap();

    let ws = Workspace::new(dir.path()).unwrap();
    let cmds = Commands::default();
    let store = Arc::new(CodeModeStore::default());
    let tracker = Arc::new(Mutex::new(FileTracker::default()));
    let tool = make_tool(&ws, &cmds, store, tracker, None, None, None);
    let cancel = CancellationToken::new();

    let out = tool
        .run(
            &call_js(
                r##"
                // Reading real files via tools.read_file auto-strips `N | ` prefixes in parseCsv, markdownTables, and .json!
                const [mdFile, jsonFile] = await Promise.all([
                    tools.read_file({ path: "sample.md" }),
                    tools.read_file({ path: "cfg.json" }),
                ]);
                const mdFromReadFile = helpers.markdownTables(mdFile.text);
                const csvFromReadFile = helpers.parseCsv("    1 | region,rev\n    2 | US,100\n    3 | EU,200\n");

                const csv = helpers.parseCsv("name,val,desc\n\"Alice, A\",10,\"line1\nline2\"\nBob,20,\"say \"\"hi\"\"\"");
                const jsonl = helpers.parseJsonl('{"a":1}\nbad line\n{"a":2}', { skipInvalid: true });
                const hits = helpers.grep("alpha\nERR: disk full\nWARN: slow\nerr: retry", "^err:\\s*(\\w+)", { ignoreCase: true, context: 1 });
                const prices = helpers.jsonPath({ store: { items: [{ price: 10 }, { price: 25 }], extra: { price: 40 } } }, "..price");
                const st = helpers.stats([10, "20", 30, 40, 50]);
                const tables = helpers.markdownTables("# Report\n\n| Metric | Value |\n| --- | ---: |\n| Latency | 12ms |\n| QPS | 420 |\n");
                const links = helpers.extractLinks("See [Octos](https://octos.dev) and https://example.com/a. and https://octos.dev");
                const chunks = helpers.chunkText("line1\nline2\nline3\n".repeat(40), { maxChars: 120, overlap: 20 });

                // Native Rust CSV + stats over 5,000 rows in-memory without burning JS loops.
                let big = "id,score\n";
                for (let i = 1; i <= 5000; i++) big += i + "," + (i * 2) + "\n";
                const rows = helpers.parseCsv(big);
                const bigStats = helpers.stats(helpers.jsonPath(rows, "[*].score"));

                return {
                    csv_len: csv.length,
                    alice_name: csv[0].name,
                    alice_desc: csv[0].desc,
                    bob_desc: csv[1].desc,
                    jsonl_len: jsonl.length,
                    grep_count: hits.length,
                    grep_group0: hits[0].groups[0],
                    grep_before: hits[0].before[0],
                    prices,
                    st_mean: st.mean,
                    st_median: st.median,
                    st_p90: st.p90,
                    table_qps: tables[0].rows[1].Value,
                    md_read_target: mdFromReadFile[0]?.rows[0]?.Target,
                    csv_read_region: csvFromReadFile[0]?.region,
                    json_read_name: jsonFile.json?.name,
                    link_urls: links.map(l => l.url),
                    chunks_count: chunks.length,
                    big_count: bigStats.count,
                    big_max: bigStats.max,
                };
                "##,
                Some(15),
            ),
            &cancel,
        )
        .await;
    assert!(!out.is_error, "helpers test failed: {:?}", out.content);
    let parsed = parse_text(&out);
    let r = &parsed["result"];
    assert_eq!(r["csv_len"], 2);
    assert_eq!(r["alice_name"], "Alice, A");
    assert_eq!(r["alice_desc"], "line1\nline2");
    assert_eq!(r["bob_desc"], "say \"hi\"");
    assert_eq!(r["jsonl_len"], 2);
    assert_eq!(r["grep_count"], 2);
    assert_eq!(r["grep_group0"], "disk");
    assert_eq!(r["grep_before"], "alpha");
    // serde_json::Map iterates keys alphabetically ("extra" before "store").
    assert_eq!(r["prices"], json!([40, 10, 25]));
    assert_eq!(r["st_mean"], 30.0);
    assert_eq!(r["st_median"], 30.0);
    assert_eq!(r["st_p90"], 46.0);
    assert_eq!(r["table_qps"], "420");
    assert_eq!(r["md_read_target"], "1000");
    assert_eq!(r["csv_read_region"], "US");
    assert_eq!(r["json_read_name"], "octos");
    assert_eq!(
        r["link_urls"],
        json!(["https://octos.dev", "https://example.com/a"])
    );
    assert!(r["chunks_count"].as_u64().unwrap_or(0) >= 6);
    assert_eq!(r["big_count"], 5000);
    assert_eq!(r["big_max"], 10000.0);
}

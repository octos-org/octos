//! Programmatic tool calling (`run_code` / CodeMode) powered by `boa_engine`.
//!
//! Lets the model write short async JavaScript to batch read-only inspections
//! (`Promise.all` / `Promise.allSettled` over `tools.read_file`, `tools.search`,
//! `tools.board_read`, `tools.board_task_list`, `tools.memory_search`, `tools.memory_load`),
//! filter/aggregate data in-process, persist intermediate structured results via
//! `store(k, v)` / `load(k)`, and return only a compact synthesis (<= 40 KB, spilled to
//! `.octos/spill/` if larger) so raw file dumps never bloat the LLM transcript.

pub(crate) mod helpers;
pub mod runtime;
pub mod store;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use eyre::{Result, bail};
use globset::Glob;
use octos_kernel::{Output, Tools};
use octos_llm::{Block, ToolCall, ToolSpec};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::board::{BoardHandle, tools::BoardTools};
use crate::context_aging::FileTracker;
use crate::exec::Commands;
use crate::mcp::McpManager;
use crate::memory::{MemoryHandle, MemoryTools};
use crate::tools::{self, spill};
use crate::workspace::Workspace;

pub use store::CodeModeStore;

use runtime::{
    DEFAULT_TIMEOUT_SECS, MAX_OUTPUT_BYTES, MAX_PARALLEL_SUBCALLS, MAX_SUBCALLS, MAX_TIMEOUT_SECS,
    SubcallRequest, SubcallResponse, execute_js_sandbox,
};

/// Read-only built-in inspection tools permitted inside `run_code`.
/// Connected read-only MCP tools (e.g. `mcp__web-tools__web_search`, `mcp__web-tools__web_fetch`,
/// or any MCP tool declaring `annotations.readOnlyHint = true` without `destructiveHint = true`)
/// are merged dynamically when permitted by `active_tools`.
/// Mutating tools (`exec_command`, `write_file`, `edit_file`, `apply_patch`), `subagent`,
/// and recursive `run_code` are NEVER exposed inside the JS sandbox.
const CODEMODE_CANDIDATE_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "search",
    "web_fetch",
    "web_search",
    "board_read",
    "board_task_list",
    "memory_search",
    "memory_load",
];

fn format_tool_usage(name: &str) -> String {
    if name.contains('-') {
        format!("`tools[{name:?}](args)`")
    } else {
        format!("`tools.{name}(args)`")
    }
}

pub(crate) fn run_code_spec(available_tools: &[String]) -> ToolSpec {
    const MAX_LISTED_MCP: usize = 6;
    let mut listed: Vec<String> = Vec::new();
    let mut extra_mcp = 0usize;
    let mut mcp_listed = 0usize;
    for name in available_tools {
        if name.starts_with("mcp__") {
            if mcp_listed < MAX_LISTED_MCP {
                listed.push(format_tool_usage(name));
                mcp_listed += 1;
            } else {
                extra_mcp += 1;
            }
        } else {
            listed.push(format_tool_usage(name));
        }
    }
    if extra_mcp > 0 {
        listed.push(format!(
            "plus {extra_mcp} read-only MCP tools via `tools.call(name, args)`"
        ));
    }
    let list = listed.join(", ");
    ToolSpec {
        name: "run_code".into(),
        description: format!(
            "Run an async JavaScript snippet in a hermetic Boa JS sandbox (zero direct filesystem/network/env access) \
             to batch and filter read-only tool calls programmatically without polluting the conversation transcript. \
             Available async tools: {list} (plus `tools.call(name, args)`; each returns `{{ ok, is_error, text, raw, json }}`), \
             `Promise.all` / `Promise.allSettled`, `console.log(...)`, and session-scoped `store(key, value)` / `load(key)` / `store_keys()`. \
             Fast native Rust helpers (zero JS loop overhead; auto-strip `read_file` line-number prefixes): \
             `helpers.parseCsv(text, {{ delimiter, headers, trim, skipEmpty, maxRows }})`, \
             `helpers.parseJsonl(text, {{ skipInvalid, maxRows }})`, \
             `helpers.grep(text, pattern, {{ ignoreCase, multiline, maxMatches, context }})`, \
             `helpers.jsonPath(data, path)`, \
             `helpers.stats(numbers)`, \
             `helpers.markdownTables(text)`, \
             `helpers.extractLinks(text)`, \
             `helpers.chunkText(text, {{ maxChars, overlap }})`, \
             `helpers.stripLineNumbers(text)`. \
             Limits: max {MAX_SUBCALLS} nested subcalls ({MAX_PARALLEL_SUBCALLS} parallel), default {DEFAULT_TIMEOUT_SECS}s timeout (max {MAX_TIMEOUT_SECS}s). \
             Use `return <value>;` to return a concise structured result."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Async JavaScript function body (top-level `await` and `return` are supported)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TIMEOUT_SECS,
                    "description": "Optional wall-clock timeout in seconds (default 60, max 180)."
                }
            },
            "required": ["code"]
        }),
    }
}

/// Model-visible `run_code` tool wired into `octos_harness::Agent`.
pub(crate) struct CodeModeTool<'a> {
    pub(crate) workspace: &'a Workspace,
    pub(crate) commands: &'a Commands,
    pub(crate) sandbox: bool,
    pub(crate) unrestricted_host: bool,
    pub(crate) file_tracker: Arc<Mutex<FileTracker>>,
    pub(crate) store: Arc<CodeModeStore>,
    pub(crate) board: Option<&'a BoardHandle>,
    pub(crate) memory: Option<&'a MemoryHandle>,
    pub(crate) mcp: Option<&'a McpManager>,
    pub(crate) allowed_tools: Vec<String>,
}

// Apply the same deny list before exposing a tool directly or through JS.
pub(crate) fn tool_disabled(disabled: &[String], name: &str) -> bool {
    disabled.iter().any(|d| {
        d == name
            || (name == "list_dir" && d == "read_file")
            || (name.starts_with("mcp__")
                && match d.as_str() {
                    "web_search" => {
                        name.ends_with("__web_search") || name.ends_with("__deep_search")
                    }
                    "web_fetch" => name.ends_with("__web_fetch"),
                    _ => false,
                })
    })
}

impl<'a> CodeModeTool<'a> {
    pub(crate) fn resolve_allowed(
        active_tools: Option<&[String]>,
        disabled: &[String],
        has_board: bool,
        has_memory: bool,
        mcp: Option<&McpManager>,
    ) -> Vec<String> {
        if tool_disabled(disabled, "run_code") {
            return Vec::new();
        }
        let mut allowed: Vec<String> = CODEMODE_CANDIDATE_TOOLS
            .iter()
            .filter(|&&name| match name {
                "board_read" | "board_task_list" => has_board,
                "memory_search" | "memory_load" => has_memory,
                _ => true,
            })
            .filter(|&&name| {
                // `list_dir` is a CodeMode convenience bound to `read_file` permission.
                let gate_name = if name == "list_dir" {
                    "read_file"
                } else {
                    name
                };
                active_tools.is_none_or(|allow| allow.iter().any(|a| a == gate_name))
            })
            .map(|&name| name.to_string())
            .collect();

        if let Some(manager) = mcp {
            for mcp_name in manager.read_only_tool_names() {
                if active_tools.is_none_or(|allow| allow.iter().any(|a| a == &mcp_name))
                    && !allowed.contains(&mcp_name)
                {
                    allowed.push(mcp_name);
                }
            }
        }
        allowed.retain(|name| !tool_disabled(disabled, name));
        allowed
    }

    async fn dispatch_subcall(
        &self,
        req: &SubcallRequest,
        cancel: &CancellationToken,
    ) -> SubcallResponse {
        let call = ToolCall {
            id: "cm_sub".into(),
            name: req.tool_name.clone(),
            arguments: req.arguments.clone(),
            invalid_arguments: false,
            signature: None,
        };
        let out: Output = match req.tool_name.as_str() {
            "read_file" | "search" | "web_fetch" | "web_search" => {
                // Pass `None` for `file_cache`: nested CodeMode reads never enter the main
                // model transcript, so they must always return real file text to JS and must
                // not falsely mark the file as already present in model context.
                let res = tools::run_with_policy_and_cache(
                    self.workspace,
                    self.commands,
                    &call,
                    self.sandbox,
                    self.unrestricted_host,
                    false,
                    None,
                )
                .await;
                tools::output(res)
            }
            "list_dir" => {
                let res = list_dir_structured(self.workspace, &req.arguments, self.sandbox);
                tools::output(res)
            }
            "board_read" | "board_task_list" => match self.board {
                Some(handle) => {
                    let bt = BoardTools {
                        handle,
                        allowed: Some(&self.allowed_tools),
                    };
                    bt.run(&call, cancel).await
                }
                None => Output::error("blackboard is not attached to this session"),
            },
            "memory_search" | "memory_load" => match self.memory {
                Some(handle) => {
                    let mt = MemoryTools {
                        handle,
                        allowed: Some(&self.allowed_tools),
                    };
                    mt.run(&call, cancel).await
                }
                None => Output::error("memory is not attached to this session"),
            },
            other => match self.mcp {
                Some(manager)
                    if manager.is_read_only(other)
                        && self.allowed_tools.iter().any(|t| t == other) =>
                {
                    tools::output(manager.call(&call).await)
                }
                _ => Output::error(format!("tool `{other}` is not available in run_code")),
            },
        };

        // Record nested read_file/search paths into the session's `<read-files>` anti-amnesia ledger!
        self.file_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe_tool(&call, out.is_error);

        let text = out
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        SubcallResponse {
            ok: !out.is_error,
            is_error: out.is_error,
            text,
        }
    }
}

#[async_trait]
impl Tools for CodeModeTool<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![run_code_spec(&self.allowed_tools)]
    }

    fn read_only(&self, _call: &ToolCall) -> bool {
        true
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        let Some(code) = call.arguments["code"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        else {
            return Output::error("run_code requires a non-empty `code` string");
        };
        let timeout_secs = call.arguments["timeout_secs"]
            .as_u64()
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let timeout = Duration::from_secs(timeout_secs);

        let (subcall_tx, mut subcall_rx) = mpsc::unbounded_channel::<SubcallRequest>();
        let sem = Arc::new(Semaphore::new(MAX_PARALLEL_SUBCALLS));
        let dispatch_cancel = cancel.child_token();

        // Run JS VM and nested subcall dispatcher concurrently in the same async scope
        // so `&self` borrows stay valid without requiring `'static` clones of `Workspace`.
        let vm_done_cancel = dispatch_cancel.clone();
        let vm_cancel = dispatch_cancel.clone();
        let vm_fut = async move {
            let res = execute_js_sandbox(
                code.to_string(),
                self.allowed_tools.clone(),
                self.store.clone(),
                subcall_tx,
                timeout,
                vm_cancel,
            )
            .await;
            vm_done_cancel.cancel();
            res
        };

        let dispatch_fut = async {
            let mut in_flight = futures::stream::FuturesUnordered::new();
            loop {
                tokio::select! {
                    biased;
                    _ = dispatch_cancel.cancelled() => break,
                    Some(()) = in_flight.next_if_non_empty() => {}
                    maybe_req = subcall_rx.recv() => {
                        let Some(req) = maybe_req else {
                            // Drain remaining in-flight subcalls before returning.
                            use futures::StreamExt as _;
                            while in_flight.next().await.is_some() {}
                            break;
                        };
                        let sem_clone = sem.clone();
                        let dc = dispatch_cancel.clone();
                        in_flight.push(async move {
                            let Ok(_permit) = sem_clone.acquire_owned().await else {
                                return;
                            };
                            let resp = self.dispatch_subcall(&req, &dc).await;
                            let _ = req.reply_tx.send(resp);
                        });
                    }
                }
            }
        };

        let (run_res, ()) = futures::future::join(vm_fut, dispatch_fut).await;

        let mut payload = json!({
            "ok": run_res.ok,
            "subcalls_used": run_res.subcalls_used,
            "result": run_res.return_value,
        });
        if !run_res.logs.is_empty() {
            payload["logs"] = json!(run_res.logs);
        }
        if let Some(err) = run_res.error {
            payload["error"] = json!(err);
        }
        let mut text =
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
        if text.len() > MAX_OUTPUT_BYTES {
            // Spill large CodeMode outputs safely into `<workspace>/.octos/spill/`!
            let raw = Output {
                content: vec![Block::Text { text }],
                is_error: !run_res.ok,
            };
            spill::apply_spill_to_output(self.workspace, "run_code", raw)
        } else {
            crate::context::truncate(&mut text, MAX_OUTPUT_BYTES);
            Output {
                content: vec![Block::Text { text }],
                is_error: !run_res.ok,
            }
        }
    }
}

fn list_dir_structured(
    workspace: &Workspace,
    args: &Value,
    confined: bool,
) -> Result<tools::Output> {
    let raw_path = args["path"].as_str().unwrap_or(".");
    let path = Path::new(raw_path);
    let root = if path.is_absolute() {
        path.canonicalize()?
    } else {
        workspace.root().join(path).canonicalize()?
    };
    let in_read_root = workspace
        .read_root_paths()
        .iter()
        .any(|allowed| root.starts_with(allowed));
    if confined && !root.starts_with(workspace.root()) && !in_read_root {
        bail!("list_dir path is outside the workspace");
    }
    if !root.is_dir() {
        bail!("list_dir target `{raw_path}` is not a directory");
    }
    let recursive = args["recursive"].as_bool().unwrap_or(false);
    let max_entries = args["max_entries"].as_u64().unwrap_or(200).clamp(1, 1_000) as usize;
    let glob = args["glob"]
        .as_str()
        .map(|pattern| Glob::new(pattern).map(|g| g.compile_matcher()))
        .transpose()?;

    let mut walker = ignore::WalkBuilder::new(&root);
    walker
        .max_depth(if recursive { None } else { Some(1) })
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .follow_links(false)
        .filter_entry(|e| e.file_name() != ".git");

    let mut entries = Vec::new();
    let mut truncated = false;
    const MAX_WALK_SCAN: usize = 20_000;
    for (walked, entry) in walker.build().enumerate() {
        if walked >= MAX_WALK_SCAN {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        let relative = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        if glob.as_ref().is_some_and(|g| !g.is_match(relative)) {
            continue;
        }
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        let meta = entry.metadata().ok();
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        let size = if is_dir {
            0
        } else {
            meta.map_or(0, |m| m.len())
        };
        entries.push(json!({
            "path": relative.to_string_lossy().replace('\\', "/"),
            "is_dir": is_dir,
            "size": size,
        }));
    }
    entries.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });
    let payload = json!({
        "path": raw_path,
        "entries": entries,
        "truncated": truncated,
    });
    Ok(tools::Output::text(
        serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string()),
    ))
}

/// Helper extension so `select!` only polls `FuturesUnordered::next` when non-empty.
trait FuturesUnorderedExt {
    async fn next_if_non_empty(&mut self) -> Option<()>;
}

impl<F: std::future::Future<Output = ()>> FuturesUnorderedExt
    for futures::stream::FuturesUnordered<F>
{
    async fn next_if_non_empty(&mut self) -> Option<()> {
        if self.is_empty() {
            std::future::pending::<Option<()>>().await
        } else {
            use futures::StreamExt as _;
            self.next().await
        }
    }
}

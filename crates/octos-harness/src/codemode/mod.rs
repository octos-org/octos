//! Programmatic tool calling (`run_code` / CodeMode) powered by `boa_engine`.
//!
//! Lets the model write short async JavaScript to batch read-only inspections
//! (`Promise.all` / `Promise.allSettled` over `tools.read_file`, `tools.search`,
//! `tools.board_read`, `tools.board_task_list`, `tools.memory_search`, `tools.memory_load`),
//! filter/aggregate data in-process, persist intermediate structured results via
//! `store(k, v)` / `load(k)`, and return only a compact synthesis (<= 40 KB, spilled to
//! `.octos/spill/` if larger) so raw file dumps never bloat the LLM transcript.

pub mod runtime;
pub mod store;

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use octos_kernel::{Output, Tools};
use octos_llm::{Block, ToolCall, ToolSpec};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::board::{BoardHandle, tools::BoardTools};
use crate::context_aging::FileTracker;
use crate::exec::Commands;
use crate::memory::{MemoryHandle, MemoryTools};
use crate::tools::{self, spill};
use crate::workspace::Workspace;

pub use store::CodeModeStore;

use runtime::{
    DEFAULT_TIMEOUT_SECS, MAX_OUTPUT_BYTES, MAX_PARALLEL_SUBCALLS, MAX_SUBCALLS, MAX_TIMEOUT_SECS,
    SubcallRequest, SubcallResponse, execute_js_sandbox,
};

/// Read-only inspection tools permitted inside `run_code`.
/// Mutating tools (`exec_command`, `write_file`, `edit_file`, `apply_patch`), `subagent`,
/// and recursive `run_code` are NEVER exposed inside the JS sandbox.
const CODEMODE_CANDIDATE_TOOLS: &[&str] = &[
    "read_file",
    "search",
    "web_fetch",
    "web_search",
    "board_read",
    "board_task_list",
    "memory_search",
    "memory_load",
];

pub(crate) fn run_code_spec(available_tools: &[String]) -> ToolSpec {
    let list = available_tools
        .iter()
        .map(|name| format!("`tools.{name}(args)`"))
        .collect::<Vec<_>>()
        .join(", ");
    ToolSpec {
        name: "run_code".into(),
        description: format!(
            "Run an async JavaScript snippet in a hermetic Boa JS sandbox (zero filesystem/network/env access) \
             to batch and filter read-only tool calls programmatically without polluting the conversation transcript. \
             Available async helpers: {list} (each returns `{{ ok, is_error, text, json }}`), `Promise.all` / `Promise.allSettled`, \
             `console.log(...)`, and session-scoped `store(key, value)` / `load(key)` / `store_keys()`. \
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
    pub(crate) allowed_tools: Vec<String>,
}

impl<'a> CodeModeTool<'a> {
    pub(crate) fn resolve_allowed(
        active_tools: Option<&[String]>,
        has_board: bool,
        has_memory: bool,
    ) -> Vec<String> {
        CODEMODE_CANDIDATE_TOOLS
            .iter()
            .filter(|&&name| match name {
                "board_read" | "board_task_list" => has_board,
                "memory_search" | "memory_load" => has_memory,
                _ => true,
            })
            .filter(|&&name| {
                active_tools.is_none_or(|allow| allow.iter().any(|allowed| allowed == name))
            })
            .map(|&name| name.to_string())
            .collect()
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
            other => Output::error(format!("tool `{other}` is not available in run_code")),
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

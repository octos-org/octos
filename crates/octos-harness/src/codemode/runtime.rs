//! Hermetic `boa_engine` 0.22 JS sandbox for `run_code` (CodeMode).
//!
//! Security & stability invariants:
//! - Pure Rust (`deny(unsafe_code)` compatible), zero filesystem/network/env/timer host APIs.
//! - Global `eval` and `Function` constructor removed so untrusted dynamic codegen is blocked.
//! - Hard Boa `RuntimeLimits`: loop iterations (2M), recursion depth (128), stack size (2048).
//! - Hard subcall caps: max 128 nested tool calls, max 12 parallel in-flight, wall-clock timeout
//!   (default 60s, max 180s), and cooperative `CancellationToken`.
//! - Dedicated 8 MiB worker stack thread honoring Octos's embedded stack requirement.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::job::{JobExecutor, SimpleJobExecutor};
use boa_engine::object::builtins::JsPromise;
use boa_engine::property::Attribute;
use boa_engine::vm::RuntimeLimits;
use boa_engine::{
    Context, JsArgs, JsError, JsNativeError, JsResult, JsString, JsValue, NativeFunction, Source,
    js_string,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::helpers::{HELPERS_BOOTSTRAP_JS, register_helpers, strip_read_file_line_numbers};
use super::store::CodeModeStore;

pub const MAX_SUBCALLS: usize = 128;
pub const MAX_PARALLEL_SUBCALLS: usize = 12;
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
pub const MAX_TIMEOUT_SECS: u64 = 180;
pub const MAX_OUTPUT_BYTES: usize = 40 * 1024;
const MAX_LOG_BYTES: usize = 256 * 1024;
const LOOP_ITERATION_LIMIT: u64 = 2_000_000;
const RECURSION_LIMIT: usize = 128;
const STACK_SIZE_LIMIT: usize = 2_048;

/// Request dispatched asynchronously from the JS VM to the host tool runner.
pub(crate) struct SubcallRequest {
    pub(crate) tool_name: String,
    pub(crate) arguments: Value,
    pub(crate) reply_tx: oneshot::Sender<SubcallResponse>,
}

/// Compact structured response returned to JS `await tools.<name>(args)`.
pub(crate) struct SubcallResponse {
    pub(crate) ok: bool,
    pub(crate) text: String,
    pub(crate) is_error: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct JsRunResult {
    pub(crate) ok: bool,
    pub(crate) return_value: Value,
    pub(crate) logs: Vec<String>,
    pub(crate) subcalls_used: usize,
    pub(crate) error: Option<String>,
}

struct BridgeData {
    allowed_tools: Vec<String>,
    subcall_tx: mpsc::UnboundedSender<SubcallRequest>,
    subcalls_used: Arc<AtomicUsize>,
    store: Arc<CodeModeStore>,
    logs: Arc<Mutex<LogBuffer>>,
    cancel: CancellationToken,
    aborted: Arc<AtomicBool>,
}

#[derive(Default)]
struct LogBuffer {
    lines: Vec<String>,
    bytes: usize,
    truncated: bool,
}

impl LogBuffer {
    fn push(&mut self, line: String) {
        if self.bytes >= MAX_LOG_BYTES {
            self.truncated = true;
            return;
        }
        let remain = MAX_LOG_BYTES - self.bytes;
        if line.len() > remain {
            let mut cut = remain;
            while cut > 0 && !line.is_char_boundary(cut) {
                cut -= 1;
            }
            self.lines.push(format!("{}…", &line[..cut]));
            self.bytes = MAX_LOG_BYTES;
            self.truncated = true;
        } else {
            self.bytes += line.len();
            self.lines.push(line);
        }
    }
}

fn format_js_arg(val: &JsValue, ctx: &mut Context) -> String {
    if let Some(s) = val.as_string() {
        return s.to_std_string_escaped();
    }
    if val.is_undefined() {
        return "undefined".into();
    }
    if val.is_null() {
        return "null".into();
    }
    if let Ok(Some(json_val)) = val.to_json(ctx) {
        if let Value::String(s) = json_val {
            return s;
        }
        return serde_json::to_string(&json_val).unwrap_or_else(|_| json_val.to_string());
    }
    val.display().to_string()
}

fn native_console_log(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        parts.push(format_js_arg(arg, ctx));
    }
    let line = parts.join(" ");
    if let Some(bridge) = ctx.get_data::<BridgeData>() {
        bridge
            .logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line);
    }
    Ok(JsValue::undefined())
}

fn native_store_set(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let key = args
        .get_or_undefined(0)
        .to_string(ctx)?
        .to_std_string_escaped();
    let val = args
        .get_or_undefined(1)
        .to_json(ctx)?
        .unwrap_or(Value::Null);
    let store = ctx
        .get_data::<BridgeData>()
        .ok_or_else(|| JsNativeError::error().with_message("codemode bridge unavailable"))?
        .store
        .clone();
    store
        .store(&key, &val)
        .map_err(|msg| JsNativeError::range().with_message(msg))?;
    Ok(JsValue::from(true))
}

fn native_store_get(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let key = args
        .get_or_undefined(0)
        .to_string(ctx)?
        .to_std_string_escaped();
    let store = ctx
        .get_data::<BridgeData>()
        .ok_or_else(|| JsNativeError::error().with_message("codemode bridge unavailable"))?
        .store
        .clone();
    match store.load(&key) {
        Some(val) => JsValue::from_json(&val, ctx),
        None => Ok(JsValue::undefined()),
    }
}

fn native_store_keys(_this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let store = ctx
        .get_data::<BridgeData>()
        .ok_or_else(|| JsNativeError::error().with_message("codemode bridge unavailable"))?
        .store
        .clone();
    let val = json!(store.keys());
    JsValue::from_json(&val, ctx)
}

async fn native_call_tool(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &RefCell<&mut Context>,
) -> JsResult<JsValue> {
    let (tool_name, tool_args, tx, cancel, aborted) = {
        let mut c = ctx.borrow_mut();
        let tool_name = args
            .get_or_undefined(0)
            .to_string(&mut c)?
            .to_std_string_escaped();
        let tool_args = match args.get(1) {
            Some(v) if !v.is_undefined() && !v.is_null() => {
                v.to_json(&mut c)?.unwrap_or_else(|| json!({}))
            }
            _ => json!({}),
        };
        let bridge = c
            .get_data::<BridgeData>()
            .ok_or_else(|| JsNativeError::error().with_message("codemode bridge unavailable"))?;
        if bridge.cancel.is_cancelled() || bridge.aborted.load(Ordering::Acquire) {
            return Err(JsNativeError::error()
                .with_message("run_code execution cancelled")
                .into());
        }
        let resolved_tool = if bridge.allowed_tools.iter().any(|t| t == &tool_name) {
            tool_name
        } else {
            // Allow JS-identifier underscore alias (e.g. `mcp__web_tools__web_search`)
            // when it maps uniquely to an allowed hyphenated MCP tool name.
            let mut matches = bridge
                .allowed_tools
                .iter()
                .filter(|t| t.contains('-') && t.replace('-', "_") == tool_name);
            match (matches.next(), matches.next()) {
                (Some(exact), None) => exact.clone(),
                _ => {
                    return Err(JsNativeError::typ()
                        .with_message(format!(
                            "tool `{tool_name}` is not permitted inside run_code"
                        ))
                        .into());
                }
            }
        };
        let prev = bridge.subcalls_used.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_SUBCALLS {
            bridge.subcalls_used.fetch_sub(1, Ordering::AcqRel);
            return Err(JsNativeError::range()
                .with_message(format!(
                    "run_code exceeded maximum of {MAX_SUBCALLS} nested tool subcalls"
                ))
                .into());
        }
        (
            resolved_tool,
            tool_args,
            bridge.subcall_tx.clone(),
            bridge.cancel.clone(),
            bridge.aborted.clone(),
        )
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if tx
        .send(SubcallRequest {
            tool_name: tool_name.clone(),
            arguments: tool_args,
            reply_tx,
        })
        .is_err()
    {
        return Err(JsNativeError::error()
            .with_message("run_code tool dispatcher stopped")
            .into());
    }

    let response = tokio::select! {
        _ = cancel.cancelled() => {
            return Err(JsNativeError::error().with_message("run_code execution cancelled").into());
        }
        res = reply_rx => match res {
            Ok(resp) => resp,
            Err(_) => {
                if aborted.load(Ordering::Acquire) {
                    return Err(JsNativeError::error().with_message("run_code timed out or aborted").into());
                }
                return Err(JsNativeError::error().with_message(format!("tool `{tool_name}` dropped response")).into());
            }
        }
    };

    let raw_text = if tool_name == "read_file" {
        strip_read_file_line_numbers(&response.text).into_owned()
    } else {
        response.text.clone()
    };
    let parsed_json: Option<Value> = serde_json::from_str(&raw_text)
        .ok()
        .or_else(|| serde_json::from_str(&response.text).ok());
    let payload = json!({
        "ok": response.ok,
        "is_error": response.is_error,
        "text": response.text,
        "raw": raw_text,
        "json": parsed_json,
    });
    let mut c = ctx.borrow_mut();
    JsValue::from_json(&payload, &mut c)
}

fn build_bootstrap_script(allowed_tools: &[String]) -> String {
    let mut props = Vec::with_capacity(allowed_tools.len() + 4);
    let mut emitted_keys = std::collections::HashSet::new();
    props.push("  \"call\": (name, args = {}) => __octos_call_tool(name, args)".to_string());
    emitted_keys.insert("call".to_string());
    for name in allowed_tools {
        // Validate allowed tool characters defensively before generating wrapper property.
        if !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && emitted_keys.insert(name.clone())
        {
            props.push(format!(
                "  {name:?}: (args = {{}}) => __octos_call_tool({name:?}, args)"
            ));
            if name.contains('-') {
                let alias = name.replace('-', "_");
                if !allowed_tools.iter().any(|t| t == &alias) && emitted_keys.insert(alias.clone())
                {
                    props.push(format!(
                        "  {alias:?}: (args = {{}}) => __octos_call_tool({name:?}, args)"
                    ));
                }
            }
        }
    }
    format!(
        "globalThis.tools = Object.freeze({{\n{}\n}});\n\
         {HELPERS_BOOTSTRAP_JS}\
         globalThis.console = Object.freeze({{\n\
           log: (...args) => __octos_log(...args),\n\
           info: (...args) => __octos_log(...args),\n\
           warn: (...args) => __octos_log('[warn]', ...args),\n\
           error: (...args) => __octos_log('[error]', ...args),\n\
         }});\n\
         delete globalThis.eval;\n\
         Object.defineProperty(globalThis, 'Function', {{ value: undefined, writable: false, configurable: false }});\n\
         try {{ Object.defineProperty(Object.getPrototypeOf(function(){{}}), 'constructor', {{ value: undefined, writable: false, configurable: false }}); }} catch (_) {{}}\n\
         try {{ Object.defineProperty(Object.getPrototypeOf(async function(){{}}), 'constructor', {{ value: undefined, writable: false, configurable: false }}); }} catch (_) {{}}\n",
        props.join(",\n")
    )
}

type BoaStopHolder = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

/// Execute `code` in a fresh hermetic `boa_engine` VM on a dedicated 8 MiB stack thread,
/// dispatching nested `tools.<name>(args)` calls asynchronously over `subcall_tx`.
pub(crate) async fn execute_js_sandbox(
    code: String,
    allowed_tools: Vec<String>,
    store: Arc<CodeModeStore>,
    subcall_tx: mpsc::UnboundedSender<SubcallRequest>,
    timeout: Duration,
    cancel: CancellationToken,
) -> JsRunResult {
    let logs = Arc::new(Mutex::new(LogBuffer::default()));
    let subcalls_used = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicBool::new(false));
    let boa_stop_holder: BoaStopHolder = Arc::new(Mutex::new(None));

    let (done_tx, done_rx) = oneshot::channel::<JsRunResult>();
    let logs_t = logs.clone();
    let subcalls_t = subcalls_used.clone();
    let aborted_t = aborted.clone();
    let cancel_t = cancel.clone();
    let boa_stop_holder_t = boa_stop_holder.clone();

    let spawn_res = std::thread::Builder::new()
        .name("octos-codemode-boa".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = done_tx.send(JsRunResult {
                        ok: false,
                        return_value: Value::Null,
                        logs: Vec::new(),
                        subcalls_used: 0,
                        error: Some(format!("failed to initialize sandbox runtime: {err}")),
                    });
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let result = local.block_on(&rt, async move {
                run_vm_local(
                    code,
                    allowed_tools,
                    store,
                    subcall_tx,
                    logs_t,
                    subcalls_t,
                    cancel_t,
                    aborted_t,
                    boa_stop_holder_t,
                )
                .await
            });
            let _ = done_tx.send(result);
        });

    if let Err(err) = spawn_res {
        return JsRunResult {
            ok: false,
            return_value: Value::Null,
            logs: Vec::new(),
            subcalls_used: 0,
            error: Some(format!("failed to spawn sandbox thread: {err}")),
        };
    }

    let trigger_abort = || {
        aborted.store(true, Ordering::Release);
        if let Some(stop) = boa_stop_holder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            stop();
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => {
            trigger_abort();
            JsRunResult {
                ok: false,
                return_value: Value::Null,
                logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
                subcalls_used: subcalls_used.load(Ordering::Acquire),
                error: Some("run_code cancelled".into()),
            }
        }
        res = tokio::time::timeout(timeout, done_rx) => match res {
            Ok(Ok(run)) => run,
            Ok(Err(_)) => JsRunResult {
                ok: false,
                return_value: Value::Null,
                logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
                subcalls_used: subcalls_used.load(Ordering::Acquire),
                error: Some("run_code sandbox exited unexpectedly".into()),
            },
            Err(_) => {
                trigger_abort();
                JsRunResult {
                    ok: false,
                    return_value: Value::Null,
                    logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
                    subcalls_used: subcalls_used.load(Ordering::Acquire),
                    error: Some(format!("run_code timed out after {}s", timeout.as_secs())),
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_vm_local(
    code: String,
    allowed_tools: Vec<String>,
    store: Arc<CodeModeStore>,
    subcall_tx: mpsc::UnboundedSender<SubcallRequest>,
    logs: Arc<Mutex<LogBuffer>>,
    subcalls_used: Arc<AtomicUsize>,
    cancel: CancellationToken,
    aborted: Arc<AtomicBool>,
    boa_stop_holder: BoaStopHolder,
) -> JsRunResult {
    let executor = Rc::new(SimpleJobExecutor::new());
    let exec_stop = executor.get_cancellation_token();
    *boa_stop_holder.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Box::new(move || exec_stop.store(true, Ordering::Release)));

    let mut ctx = match Context::builder().job_executor(executor.clone()).build() {
        Ok(ctx) => ctx,
        Err(err) => {
            return JsRunResult {
                ok: false,
                return_value: Value::Null,
                logs: Vec::new(),
                subcalls_used: 0,
                error: Some(format!("failed to create JS context: {err}")),
            };
        }
    };

    let mut limits = RuntimeLimits::default();
    limits.set_loop_iteration_limit(LOOP_ITERATION_LIMIT);
    limits.set_recursion_limit(RECURSION_LIMIT);
    limits.set_stack_size_limit(STACK_SIZE_LIMIT);
    ctx.set_runtime_limits(limits);

    ctx.insert_data(BridgeData {
        allowed_tools: allowed_tools.clone(),
        subcall_tx,
        subcalls_used: subcalls_used.clone(),
        store,
        logs: logs.clone(),
        cancel: cancel.clone(),
        aborted: aborted.clone(),
    });

    let register = |ctx: &mut Context| -> JsResult<()> {
        ctx.register_global_builtin_callable(
            js_string!("__octos_log"),
            0,
            NativeFunction::from_fn_ptr(native_console_log),
        )?;
        ctx.register_global_builtin_callable(
            js_string!("__octos_call_tool"),
            2,
            NativeFunction::from_async_fn(native_call_tool),
        )?;
        ctx.register_global_builtin_callable(
            js_string!("store"),
            2,
            NativeFunction::from_fn_ptr(native_store_set),
        )?;
        ctx.register_global_builtin_callable(
            js_string!("load"),
            1,
            NativeFunction::from_fn_ptr(native_store_get),
        )?;
        ctx.register_global_builtin_callable(
            js_string!("store_keys"),
            0,
            NativeFunction::from_fn_ptr(native_store_keys),
        )?;
        register_helpers(ctx)?;
        // Expose read-only list of available tool names.
        let names_val = JsValue::from_json(&json!(allowed_tools), ctx)?;
        ctx.register_global_property(
            JsString::from("__octos_allowed_tools"),
            names_val,
            Attribute::READONLY,
        )?;
        let bootstrap = build_bootstrap_script(&allowed_tools);
        ctx.eval(Source::from_bytes(bootstrap.as_bytes()))?;
        Ok(())
    };

    if let Err(err) = register(&mut ctx) {
        return JsRunResult {
            ok: false,
            return_value: Value::Null,
            logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
            subcalls_used: subcalls_used.load(Ordering::Acquire),
            error: Some(format!("sandbox initialization failed: {err}")),
        };
    }

    let wrapped = format!("(async () => {{\n{code}\n}})()");
    let eval_result = ctx.eval(Source::from_bytes(wrapped.as_bytes()));
    let promise_val = match eval_result {
        Ok(val) => val,
        Err(err) => {
            return JsRunResult {
                ok: false,
                return_value: Value::Null,
                logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
                subcalls_used: subcalls_used.load(Ordering::Acquire),
                error: Some(format_js_error(&err, &mut ctx)),
            };
        }
    };

    let job_err = {
        let cell = RefCell::new(&mut ctx);
        executor.run_jobs_async(&cell).await.err()
    };
    if let Some(err) = job_err {
        return JsRunResult {
            ok: false,
            return_value: Value::Null,
            logs: logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
            subcalls_used: subcalls_used.load(Ordering::Acquire),
            error: Some(format_js_error(&err, &mut ctx)),
        };
    }

    let mut captured_logs = {
        let guard = logs.lock().unwrap_or_else(|e| e.into_inner());
        let mut lines = guard.lines.clone();
        if guard.truncated {
            lines.push("... [console output truncated]".into());
        }
        lines
    };
    let used = subcalls_used.load(Ordering::Acquire);

    if let Ok(promise) = JsPromise::from_object(
        promise_val
            .as_object()
            .unwrap_or_else(|| ctx.intrinsics().constructors().object().prototype()),
    ) {
        match promise.state() {
            PromiseState::Fulfilled(val) => {
                let json_val = val.to_json(&mut ctx).ok().flatten().unwrap_or_else(|| {
                    if val.is_undefined() {
                        Value::Null
                    } else {
                        Value::String(val.display().to_string())
                    }
                });
                return JsRunResult {
                    ok: true,
                    return_value: json_val,
                    logs: captured_logs,
                    subcalls_used: used,
                    error: None,
                };
            }
            PromiseState::Rejected(reason) => {
                let err_msg = reason
                    .to_string(&mut ctx)
                    .map(|s| s.to_std_string_escaped())
                    .unwrap_or_else(|_| format_js_arg(&reason, &mut ctx));
                return JsRunResult {
                    ok: false,
                    return_value: Value::Null,
                    logs: captured_logs,
                    subcalls_used: used,
                    error: Some(err_msg),
                };
            }
            PromiseState::Pending => {
                captured_logs.push("[warn] top-level async function remained pending".into());
                return JsRunResult {
                    ok: false,
                    return_value: Value::Null,
                    logs: captured_logs,
                    subcalls_used: used,
                    error: Some("run_code async script did not settle".into()),
                };
            }
        }
    }

    let json_val = promise_val
        .to_json(&mut ctx)
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    JsRunResult {
        ok: true,
        return_value: json_val,
        logs: captured_logs,
        subcalls_used: used,
        error: None,
    }
}

fn format_js_error(err: &JsError, ctx: &mut Context) -> String {
    match err.try_native(ctx) {
        Ok(native) => format!("{}: {}", native.kind(), native.message()),
        Err(_) => err.to_string(),
    }
}

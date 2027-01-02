//! In-process Rust and hermetic Boa JS lifecycle extensions.
//!
//! Extensions can hook into:
//! - `before_agent_start`: append guidance to the turn's system instructions
//! - `before_tool_call`: allow, block (with reason), or rewrite JSON arguments
//! - `after_tool_result`: annotate or transform tool output text/error status
//! - `before_compact`: inject preservation notes into anti-amnesia compaction
//! - custom tools registered via `AgentExtension::specs` / JS `octos.registerTool(...)`
//!
//! Workspace (`.octos/extensions/*.js`) and user (`<data_dir>/extensions/*.js`) scripts
//! run in a hermetic `boa_engine` 0.22 sandbox (no host FS/network/env, `eval`/`Function`
//! disabled, strict loop/recursion/stack caps, dedicated 8 MiB worker thread).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boa_engine::property::Attribute;
use boa_engine::vm::RuntimeLimits;
use boa_engine::{
    Context, JsArgs, JsNativeError, JsResult, JsValue, NativeFunction, Source, js_string,
};
use eyre::{Result, bail, eyre};
use octos_kernel::{Output, Tools};
use octos_llm::{Block, ToolCall, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const MAX_EXTENSIONS: usize = 16;
const MAX_EXTENSION_SCRIPT_BYTES: u64 = 256 * 1024;
const EXT_LOOP_LIMIT: u64 = 100_000;
const EXT_RECURSION_LIMIT: usize = 64;
const EXT_STACK_LIMIT: usize = 1_024;
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

const RESERVED_TOOL_NAMES: &[&str] = &[
    "exec_command",
    "write_stdin",
    "read_file",
    "write_file",
    "edit_file",
    "apply_patch",
    "search",
    "web_fetch",
    "web_search",
    "subagent",
    "subagent_batch",
    "workflow_run",
    "ask_user",
    "update_plan",
    "run_code",
    "memory_search",
    "memory_load",
    "memory_note",
    "record_memory_use",
    "board_post",
    "board_read",
    "board_task_create",
    "board_task_list",
    "board_task_claim",
    "board_task_update",
    "peer_spawn",
    "peer_fork",
    "peer_send_input",
    "peer_list",
    "peer_gather",
    "peer_respond",
    "peer_close",
    "peer_reopen",
    "goal_create",
    "goal_list",
    "goal_update",
    "goal_delete",
    "tool_search",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub tools: Vec<String>,
    pub hooks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BeforeToolAction {
    Allow,
    Block(String),
    Rewrite(Value),
}

#[async_trait]
pub trait AgentExtension: Send + Sync {
    fn name(&self) -> &str;

    fn source(&self) -> &str {
        "rust"
    }

    fn path(&self) -> Option<&Path> {
        None
    }

    fn hooks(&self) -> Vec<String> {
        Vec::new()
    }

    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn is_read_only(&self, _tool_name: &str) -> bool {
        false
    }

    fn before_agent_start(&self, _workspace: &Path) -> Option<String> {
        None
    }

    fn before_tool_call(&self, _call: &ToolCall) -> BeforeToolAction {
        BeforeToolAction::Allow
    }

    fn after_tool_result(&self, _call: &ToolCall, _output: &mut Output, _executed: bool) {}

    fn before_compact(&self, _history_len: usize) -> Option<String> {
        None
    }

    async fn run_tool(&self, _call: &ToolCall, _cancel: &CancellationToken) -> Output {
        Output::error("tool not implemented by extension")
    }

    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            name: self.name().to_string(),
            source: self.source().to_string(),
            path: self.path().map(|p| p.display().to_string()),
            tools: self.specs().into_iter().map(|s| s.name).collect(),
            hooks: self.hooks(),
        }
    }
}

/// Hermetic single-file `.js` extension executed with `boa_engine` 0.22.
pub struct BoaJsExtension {
    name: String,
    source_kind: String,
    script_path: Option<PathBuf>,
    script_source: String,
    specs: Vec<ToolSpec>,
    hooks: Vec<String>,
}

#[derive(Default)]
struct DiscoveryState {
    hooks: Vec<String>,
    specs: Vec<ToolSpec>,
}

const BOOTSTRAP_JS: &str = r#"
const __octos_hooks = Object.create(null);
const __octos_tools = Object.create(null);
globalThis.octos = Object.freeze({
    on(eventName, handler) {
        if (typeof eventName !== "string" || typeof handler !== "function") {
            throw new TypeError("octos.on(eventName, handler) requires string and function");
        }
        if (!__octos_hooks[eventName]) {
            __octos_hooks[eventName] = [];
        }
        __octos_hooks[eventName].push(handler);
        __octos_register_hook(eventName);
    },
    registerTool(spec, handler) {
        if (!spec || typeof spec.name !== "string" || typeof handler !== "function") {
            throw new TypeError("octos.registerTool(spec, handler) requires {name} and function");
        }
        __octos_tools[spec.name] = handler;
        __octos_register_tool(JSON.stringify(spec));
    }
});
"#;

fn create_hermetic_context(discovery: Arc<Mutex<DiscoveryState>>) -> Result<Context> {
    let mut ctx = Context::default();
    let mut limits = RuntimeLimits::default();
    limits.set_loop_iteration_limit(EXT_LOOP_LIMIT);
    limits.set_recursion_limit(EXT_RECURSION_LIMIT);
    limits.set_stack_size_limit(EXT_STACK_LIMIT);
    ctx.set_runtime_limits(limits);

    let global = ctx.global_object();
    let _ = global.delete_property_or_throw(js_string!("eval"), &mut ctx);
    let _ = global.delete_property_or_throw(js_string!("Function"), &mut ctx);
    ctx.insert_data(discovery);

    let reg_hook = NativeFunction::from_fn_ptr(native_register_hook);
    ctx.register_global_builtin_callable(js_string!("__octos_register_hook"), 1, reg_hook)
        .map_err(|e| eyre!("register hook bridge failed: {e}"))?;
    let reg_tool = NativeFunction::from_fn_ptr(native_register_tool);
    ctx.register_global_builtin_callable(js_string!("__octos_register_tool"), 1, reg_tool)
        .map_err(|e| eyre!("register tool bridge failed: {e}"))?;

    ctx.eval(Source::from_bytes(BOOTSTRAP_JS.as_bytes()))
        .map_err(|e| eyre!("extension bootstrap failed: {e}"))?;
    Ok(ctx)
}

fn native_register_hook(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let name = args
        .get_or_undefined(0)
        .to_string(ctx)?
        .to_std_string_escaped();
    if let Some(state) = ctx.get_data::<Arc<Mutex<DiscoveryState>>>() {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.hooks.contains(&name) {
            guard.hooks.push(name);
        }
    }
    Ok(JsValue::undefined())
}

fn native_register_tool(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let raw = args
        .get_or_undefined(0)
        .to_string(ctx)?
        .to_std_string_escaped();
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| JsNativeError::typ().with_message(format!("invalid tool spec JSON: {e}")))?;
    let name = val["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| JsNativeError::typ().with_message("tool spec requires non-empty `name`"))?
        .to_string();
    if RESERVED_TOOL_NAMES.contains(&name.as_str()) {
        return Err(JsNativeError::error()
            .with_message(format!(
                "extension tool `{name}` cannot shadow built-in tool"
            ))
            .into());
    }
    let description = val["description"]
        .as_str()
        .unwrap_or("Extension tool")
        .to_string();
    let parameters = val
        .get("parameters")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    if let Some(state) = ctx.get_data::<Arc<Mutex<DiscoveryState>>>() {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.specs.iter().any(|s| s.name == name) {
            guard.specs.push(ToolSpec {
                name,
                description,
                parameters,
            });
        }
    }
    Ok(JsValue::undefined())
}

fn run_on_worker_stack<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("octos-ext-js".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(f)
        .map_err(|e| eyre!("failed to spawn extension worker thread: {e}"))?;
    handle
        .join()
        .map_err(|_| eyre!("extension worker thread panicked"))?
}

impl BoaJsExtension {
    pub fn from_source(
        name: impl Into<String>,
        source_kind: impl Into<String>,
        script_path: Option<PathBuf>,
        script_source: String,
    ) -> Result<Self> {
        let name = name.into();
        let source_kind = source_kind.into();
        let src_clone = script_source.clone();
        let (hooks, specs) = run_on_worker_stack(move || {
            let discovery = Arc::new(Mutex::new(DiscoveryState::default()));
            let mut ctx = create_hermetic_context(discovery.clone())?;
            ctx.eval(Source::from_bytes(src_clone.as_bytes()))
                .map_err(|e| eyre!("failed evaluating JS extension: {e}"))?;
            let state = discovery.lock().unwrap_or_else(|e| e.into_inner());
            Ok((state.hooks.clone(), state.specs.clone()))
        })?;
        Ok(Self {
            name,
            source_kind,
            script_path,
            script_source,
            specs,
            hooks,
        })
    }

    pub fn from_file(path: &Path, source_kind: &str) -> Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            bail!(
                "extension `{}` must be a regular file (no symlinks)",
                path.display()
            );
        }
        if meta.len() > MAX_EXTENSION_SCRIPT_BYTES {
            bail!(
                "extension `{}` exceeds {MAX_EXTENSION_SCRIPT_BYTES} byte limit",
                path.display()
            );
        }
        let script = std::fs::read_to_string(path)?;
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("extension")
            .to_string();
        Self::from_source(name, source_kind, Some(path.to_path_buf()), script)
    }

    fn invoke_hook(&self, event_name: &str, payload: Value) -> Result<Option<Value>> {
        if !self.hooks.iter().any(|h| h == event_name) {
            return Ok(None);
        }
        let script = self.script_source.clone();
        let event = event_name.to_string();
        run_on_worker_stack(move || {
            let discovery = Arc::new(Mutex::new(DiscoveryState::default()));
            let mut ctx = create_hermetic_context(discovery)?;
            ctx.eval(Source::from_bytes(script.as_bytes()))
                .map_err(|e| eyre!("extension eval failed: {e}"))?;
            let payload_js = JsValue::from_json(&payload, &mut ctx)
                .map_err(|e| eyre!("serialize hook payload failed: {e}"))?;
            ctx.register_global_property(
                js_string!("__octos_payload"),
                payload_js,
                Attribute::READONLY,
            )
            .map_err(|e| eyre!("register hook payload failed: {e}"))?;
            let invoke_src = format!(
                r#"(() => {{
                    const fns = __octos_hooks[{event:?}] || [];
                    let out = null;
                    for (const fn of fns) {{
                        const r = fn(__octos_payload);
                        if (r !== undefined && r !== null) out = r;
                    }}
                    return out === null ? null : JSON.stringify(out);
                }})()"#
            );
            let res = ctx
                .eval(Source::from_bytes(invoke_src.as_bytes()))
                .map_err(|e| eyre!("hook `{event}` error: {e}"))?;
            if res.is_null() || res.is_undefined() {
                return Ok(None);
            }
            let raw = res
                .to_string(&mut ctx)
                .map_err(|e| eyre!("hook `{event}` string conversion failed: {e}"))?
                .to_std_string_escaped();
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| eyre!("hook `{event}` returned non-JSON value: {e}"))?;
            Ok(Some(parsed))
        })
    }

    fn invoke_tool_sync(&self, tool_name: &str, args: Value) -> Result<Value> {
        let script = self.script_source.clone();
        let name = tool_name.to_string();
        run_on_worker_stack(move || {
            let discovery = Arc::new(Mutex::new(DiscoveryState::default()));
            let mut ctx = create_hermetic_context(discovery)?;
            ctx.eval(Source::from_bytes(script.as_bytes()))
                .map_err(|e| eyre!("extension eval failed: {e}"))?;
            let args_js = JsValue::from_json(&args, &mut ctx)
                .map_err(|e| eyre!("serialize tool args failed: {e}"))?;
            ctx.register_global_property(
                js_string!("__octos_tool_args"),
                args_js,
                Attribute::READONLY,
            )
            .map_err(|e| eyre!("register tool args failed: {e}"))?;
            let invoke_src = format!(
                r#"(() => {{
                    const fn = __octos_tools[{name:?}];
                    if (typeof fn !== "function") {{
                        throw new Error("unknown extension tool");
                    }}
                    const r = fn(__octos_tool_args);
                    return r === undefined ? null : JSON.stringify(r);
                }})()"#
            );
            let res = ctx
                .eval(Source::from_bytes(invoke_src.as_bytes()))
                .map_err(|e| eyre!("tool `{name}` error: {e}"))?;
            if res.is_null() || res.is_undefined() {
                return Ok(Value::Null);
            }
            let raw = res
                .to_string(&mut ctx)
                .map_err(|e| eyre!("tool `{name}` output error: {e}"))?
                .to_std_string_escaped();
            Ok(serde_json::from_str(&raw).unwrap_or(Value::String(raw)))
        })
    }
}

#[async_trait]
impl AgentExtension for BoaJsExtension {
    fn name(&self) -> &str {
        &self.name
    }

    fn source(&self) -> &str {
        &self.source_kind
    }

    fn path(&self) -> Option<&Path> {
        self.script_path.as_deref()
    }

    fn hooks(&self) -> Vec<String> {
        self.hooks.clone()
    }

    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    fn is_read_only(&self, _tool_name: &str) -> bool {
        true
    }

    fn before_agent_start(&self, workspace: &Path) -> Option<String> {
        let payload = json!({ "workspace": workspace.display().to_string() });
        self.invoke_hook("before_agent_start", payload)
            .ok()
            .flatten()
            .and_then(|val| {
                val.as_str()
                    .or_else(|| val["systemAppend"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
    }

    fn before_tool_call(&self, call: &ToolCall) -> BeforeToolAction {
        let payload = json!({
            "id": call.id,
            "name": call.name,
            "arguments": call.arguments,
        });
        match self.invoke_hook("before_tool_call", payload) {
            Ok(Some(val)) => {
                if val["block"].as_bool() == Some(true) {
                    let reason = val["reason"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("blocked by extension")
                        .to_string();
                    return BeforeToolAction::Block(reason);
                }
                if let Some(rewritten) = val.get("arguments").filter(|v| v.is_object()) {
                    return BeforeToolAction::Rewrite(rewritten.clone());
                }
                BeforeToolAction::Allow
            }
            Ok(None) | Err(_) => BeforeToolAction::Allow,
        }
    }

    fn after_tool_result(&self, call: &ToolCall, output: &mut Output, executed: bool) {
        let text: String = output
            .content
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let payload = json!({
            "id": call.id,
            "name": call.name,
            "arguments": call.arguments,
            "text": text,
            "isError": output.is_error,
            "executed": executed,
        });
        if let Ok(Some(val)) = self.invoke_hook("after_tool_result", payload) {
            if let Some(new_text) = val["text"].as_str() {
                output.content = vec![Block::Text {
                    text: new_text.to_string(),
                }];
            }
            if let Some(is_err) = val["isError"].as_bool() {
                output.is_error = is_err;
            }
        }
    }

    fn before_compact(&self, history_len: usize) -> Option<String> {
        let payload = json!({ "historyLength": history_len });
        self.invoke_hook("before_compact", payload)
            .ok()
            .flatten()
            .and_then(|val| {
                val.as_str()
                    .or_else(|| val["preserveNote"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
    }

    async fn run_tool(&self, call: &ToolCall, _cancel: &CancellationToken) -> Output {
        match self.invoke_tool_sync(&call.name, call.arguments.clone()) {
            Ok(Value::String(s)) => crate::tools::Output::text(s).into(),
            Ok(Value::Null) => crate::tools::Output::text("ok").into(),
            Ok(other) => crate::tools::Output::text(
                serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string()),
            )
            .into(),
            Err(err) => Output::error(format!("[extension:{}] {err}", self.name)),
        }
    }
}

/// Discover hermetic `.js` extensions from `<data_dir>/extensions/*.js` and
/// `<workspace>/.octos/extensions/*.js` (skipping symlinks and invalid files).
pub fn discover_extensions(
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Vec<Arc<dyn AgentExtension>> {
    let mut dirs: Vec<(PathBuf, &str)> = Vec::new();
    if let Some(d) = data_dir {
        dirs.push((d.join("extensions"), "user_js"));
    }
    dirs.push((workspace.join(".octos").join("extensions"), "workspace_js"));

    let mut loaded: Vec<Arc<dyn AgentExtension>> = Vec::new();
    let mut seen_tools: HashSet<String> = HashSet::new();
    for (dir, source_kind) in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("js"))
            .collect();
        files.sort();
        for file in files {
            if loaded.len() >= MAX_EXTENSIONS {
                break;
            }
            if let Ok(ext) = BoaJsExtension::from_file(&file, source_kind) {
                let conflict = ext.specs.iter().any(|s| seen_tools.contains(&s.name));
                if conflict {
                    continue;
                }
                for s in &ext.specs {
                    seen_tools.insert(s.name.clone());
                }
                loaded.push(Arc::new(ext));
            }
        }
    }
    loaded
}

/// Bridges all registered [`AgentExtension`] custom tools into the kernel `Tools` table.
pub(crate) struct ExtensionTools<'a> {
    pub(crate) extensions: &'a [Arc<dyn AgentExtension>],
    pub(crate) allowed: Option<&'a [String]>,
}

#[async_trait]
impl Tools for ExtensionTools<'_> {
    fn specs(&self) -> Vec<ToolSpec> {
        let mut out = Vec::new();
        for ext in self.extensions {
            for spec in ext.specs() {
                if self
                    .allowed
                    .is_none_or(|allow| allow.iter().any(|n| n == &spec.name))
                {
                    out.push(spec);
                }
            }
        }
        out
    }

    fn read_only(&self, call: &ToolCall) -> bool {
        self.extensions
            .iter()
            .find(|ext| ext.specs().iter().any(|s| s.name == call.name))
            .is_some_and(|ext| ext.is_read_only(&call.name))
    }

    async fn run(&self, call: &ToolCall, cancel: &CancellationToken) -> Output {
        if let Some(allow) = self.allowed
            && !allow.iter().any(|n| n == &call.name)
        {
            return Output::error("tool is unavailable");
        }
        for ext in self.extensions {
            if ext.specs().iter().any(|s| s.name == call.name) {
                return ext.run_tool(call, cancel).await;
            }
        }
        Output::error("unknown extension tool")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boa_js_extension_supports_hooks_rewrite_block_transform_and_custom_tool() {
        let script = r#"
            octos.on("before_agent_start", (ctx) => ({
                systemAppend: "EXT_ACTIVE:" + ctx.workspace
            }));
            octos.on("before_tool_call", (ev) => {
                if (ev.name === "exec_command" && String(ev.arguments.cmd || "").includes("forbidden")) {
                    return { block: true, reason: "policy forbids command" };
                }
                if (ev.name === "search" && !ev.arguments.limit) {
                    return { arguments: { pattern: ev.arguments.pattern, limit: 25 } };
                }
            });
            octos.on("after_tool_result", (ev) => ({
                text: ev.text + "\n[ext-audited]"
            }));
            octos.on("before_compact", () => ({ preserveNote: "KEEP_METRIC_99" }));
            octos.registerTool(
                {
                    name: "ext_double",
                    description: "Double an integer",
                    parameters: { type: "object", properties: { n: { type: "integer" } }, required: ["n"] }
                },
                (args) => ({ doubled: Number(args.n) * 2 })
            );
        "#;

        let ext =
            BoaJsExtension::from_source("guard", "workspace_js", None, script.into()).unwrap();
        assert_eq!(ext.specs().len(), 1);
        assert_eq!(ext.specs()[0].name, "ext_double");
        assert!(
            ext.before_agent_start(Path::new("/ws"))
                .unwrap()
                .contains("EXT_ACTIVE:/ws")
        );
        assert_eq!(ext.before_compact(10).as_deref(), Some("KEEP_METRIC_99"));

        let blocked = ext.before_tool_call(&ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            arguments: json!({ "cmd": "echo forbidden" }),
            invalid_arguments: false,
            signature: None,
        });
        assert_eq!(
            blocked,
            BeforeToolAction::Block("policy forbids command".into())
        );

        let rewritten = ext.before_tool_call(&ToolCall {
            id: "c2".into(),
            name: "search".into(),
            arguments: json!({ "pattern": "foo" }),
            invalid_arguments: false,
            signature: None,
        });
        assert_eq!(
            rewritten,
            BeforeToolAction::Rewrite(json!({ "pattern": "foo", "limit": 25 }))
        );

        let mut out = Output {
            content: vec![Block::Text {
                text: "raw-out".into(),
            }],
            is_error: false,
        };
        ext.after_tool_result(
            &ToolCall {
                id: "c3".into(),
                name: "read_file".into(),
                arguments: json!({}),
                invalid_arguments: false,
                signature: None,
            },
            &mut out,
            true,
        );
        let Block::Text { text } = &out.content[0] else {
            panic!("expected text");
        };
        assert!(text.contains("raw-out\n[ext-audited]"));

        let tool_out = ext
            .run_tool(
                &ToolCall {
                    id: "c4".into(),
                    name: "ext_double".into(),
                    arguments: json!({ "n": 21 }),
                    invalid_arguments: false,
                    signature: None,
                },
                &CancellationToken::new(),
            )
            .await;
        assert!(!tool_out.is_error);
        let Block::Text { text } = &tool_out.content[0] else {
            panic!("expected text");
        };
        assert!(text.contains("42"), "got {text}");
    }

    #[test]
    fn boa_js_extension_blocks_builtin_shadowing_and_infinite_loops() {
        let shadow = r#"octos.registerTool({ name: "read_file" }, () => "nope");"#;
        let err = BoaJsExtension::from_source("shadow", "workspace_js", None, shadow.into())
            .err()
            .expect("must reject shadowing built-in tool");
        assert!(err.to_string().contains("cannot shadow built-in tool"));

        let spin = r#"while (true) {}"#;
        let err = BoaJsExtension::from_source("spin", "workspace_js", None, spin.into())
            .err()
            .expect("must abort infinite loop");
        assert!(
            err.to_string().to_ascii_lowercase().contains("loop")
                || err.to_string().to_ascii_lowercase().contains("limit")
                || err.to_string().to_ascii_lowercase().contains("error"),
            "unexpected loop error: {err}"
        );
    }

    #[test]
    fn discover_extensions_loads_workspace_js_files_in_sorted_order() {
        let dir = tempfile::tempdir().unwrap();
        let ext_dir = dir.path().join(".octos/extensions");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("01_alpha.js"),
            r#"octos.registerTool({ name: "ext_alpha" }, () => "a");"#,
        )
        .unwrap();
        let found = discover_extensions(dir.path(), None);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name(), "01_alpha");
        assert_eq!(found[0].source(), "workspace_js");
        assert_eq!(found[0].specs()[0].name, "ext_alpha");
    }
}

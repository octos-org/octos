use std::{
    path::Path,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use eyre::{Result, bail, eyre};
use globset::Glob;
use octos_llm::{Block, ToolCall, ToolSpec};
use regex::Regex;
use serde_json::{Value, json};

use crate::{
    UserQuestion, context,
    exec::{Commands, DEFAULT_DEADLINE, DEFAULT_WAIT, MAX_DEADLINE, MAX_WAIT},
    fs_pool, patch,
    workspace::Workspace,
};

const OUTPUT_LIMIT: usize = 50_000;
const READ_BYTE_BUDGET: usize = 48_000;
const DEFAULT_READ_LIMIT: u64 = 1_500;

pub(crate) struct Output {
    pub content: Vec<Block>,
    pub is_error: bool,
}

impl Output {
    pub(crate) fn text(text: impl Into<String>) -> Self {
        let mut text = text.into();
        context::truncate(&mut text, OUTPUT_LIMIT);
        Self {
            content: vec![Block::Text { text }],
            is_error: false,
        }
    }

    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(text)
        }
    }
}

/// What a tool run gave, as the loop takes it.
pub(crate) fn output(result: Result<Output>) -> octos_kernel::Output {
    result
        .unwrap_or_else(|error| Output::error(error.to_string()))
        .into()
}

impl From<Output> for octos_kernel::Output {
    fn from(output: Output) -> Self {
        Self {
            content: output.content,
            is_error: output.is_error,
        }
    }
}

pub(crate) fn specs(allowed: Option<&[String]>, child: bool) -> Vec<ToolSpec> {
    let string = json!({"type":"string"});
    let int = json!({"type":"integer","minimum":0});
    let boolean = json!({"type":"boolean"});
    let mut tools = vec![
        spec(
            "exec_command",
            "Run a shell command in the workspace and wait for it to finish (default 120s, up to 600s). Use timeout_ms for a hard deadline in milliseconds (minimum 1000, e.g. 60000 for 60s), yield_time_ms to yield early in milliseconds with job_id, background=true for a long-running daemon, or job_id (optionally cancel=true) to poll/stop an existing job.",
            &[],
            json!({
                "cmd": string,
                "cwd": string,
                "yield_time_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional early yield wait in milliseconds (e.g. 10000 for 10s)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Hard deadline in milliseconds (minimum 1000 for new commands, e.g. 60000 for 60s, 300000 for 5m)."
                },
                "background": boolean,
                "job_id": int,
                "cancel": boolean
            }),
        ),
        spec(
            "read_file",
            "Read a UTF-8 file by line (default 1500 lines / ~48 KB) or list a directory. Use offset and limit to page through larger files.",
            &["path"],
            json!({"path":string,"offset":int,"limit":int}),
        ),
        spec(
            "write_file",
            "Create or replace a text file. Parent directories are created.",
            &["path", "content"],
            json!({"path":string,"content":string}),
        ),
        spec(
            "edit_file",
            "Replace exact text in a file. Pass either a single old_string/new_string pair or an atomic `edits` array of `{old_string, new_string, replace_all?}` objects to batch multiple edits to one file in a single call. Read the file first.",
            &["path"],
            json!({
                "path": string,
                "old_string": string,
                "new_string": string,
                "replace_all": boolean,
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": string,
                            "new_string": string,
                            "replace_all": boolean
                        },
                        "required": ["old_string", "new_string"]
                    }
                }
            }),
        ),
        spec(
            "apply_patch",
            "Apply a Codex patch (*** Begin Patch, Add/Update/Delete File, @@ hunks, *** End Patch). For an individual file, pass path and a unified diff.",
            &["patch"],
            json!({"path":string,"patch":string}),
        ),
        spec(
            "search",
            "Search file contents with a regex pattern or find paths with a glob. Respects ignore files. Paths are relative to the search directory.",
            &[],
            json!({"pattern":string,"glob":string,"path":string,"limit":int,"literal":boolean}),
        ),
    ];
    if !child {
        tools.push(spec(
            "subagent",
            "Delegate a focused task to a separate model context in this workspace. Optionally specify `role` (propagated to MCP servers as host-enforced identity) and `tools` (tool allowlist).",
            &["task"],
            json!({
                "task": string,
                "role": string,
                "tools": { "type": "array", "items": string }
            }),
        ));
    }
    if let Some(allowed) = allowed {
        tools.retain(|t| allowed.contains(&t.name));
    }
    tools
}

fn spec(name: &str, description: &str, required: &[&str], properties: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        parameters: json!({"type":"object","properties":properties,"required":required}),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkflowDriverInfo {
    pub(crate) server: String,
    pub(crate) workflows: Vec<String>,
    pub(crate) description: String,
}

pub(crate) fn workflow_run_spec(drivers: &[WorkflowDriverInfo]) -> ToolSpec {
    let driver_names: Vec<&str> = drivers.iter().map(|d| d.server.as_str()).collect();
    let mut all_workflows: Vec<&str> = Vec::new();
    let mut summary_lines: Vec<String> = Vec::new();
    for d in drivers {
        for w in &d.workflows {
            if !all_workflows.contains(&w.as_str()) {
                all_workflows.push(w.as_str());
            }
        }
        let desc = d.description.trim();
        let brief = if desc.chars().count() > 220 {
            let head: String = desc.chars().take(220).collect();
            format!("{head}…")
        } else {
            desc.to_string()
        };
        if d.workflows.is_empty() {
            if brief.is_empty() {
                summary_lines.push(format!("- {}", d.server));
            } else {
                summary_lines.push(format!("- {}: {brief}", d.server));
            }
        } else if brief.is_empty() {
            summary_lines.push(format!("- {} [{}]", d.server, d.workflows.join(", ")));
        } else {
            summary_lines.push(format!(
                "- {} [{}]: {brief}",
                d.server,
                d.workflows.join(", ")
            ));
        }
    }
    let tool_desc = if summary_lines.is_empty() {
        "Run a multi-role workflow driven by a connected MCP workflow driver (prepare -> parallel/serial isolated worker turns with host-enforced role identities and tool confinement -> finalize).".to_string()
    } else {
        format!(
            "Run a multi-role workflow (prepare -> isolated worker turns -> finalize). Prefer this over manual tool loops when a connected workflow fits the task. Use the finalized result to answer the user directly or perform any remaining requested actions.\nConnected workflow drivers:\n{}",
            summary_lines.join("\n")
        )
    };
    let workflow_desc = if all_workflows.is_empty() {
        "Workflow kind handled by the driver (as documented by the installed skill).".to_string()
    } else {
        format!(
            "Workflow kind handled by the driver (available: {}; read the matching SKILL.md for exact input fields).",
            all_workflows.join(", ")
        )
    };
    spec(
        "workflow_run",
        &tool_desc,
        &["workflow", "input", "next"],
        json!({
            "driver": {
                "type": "string",
                "description": format!(
                    "MCP server name exposing workflow_driver (available: {}; optional when only one driver is connected).",
                    driver_names.join(", ")
                )
            },
            "workflow": {
                "type": "string",
                "description": workflow_desc
            },
            "input": {
                "type": "object",
                "description": "Workflow-specific input payload passed to op=prepare."
            },
            "next": {
                "type": "string",
                "enum": ["reply", "continue"],
                "description": "What should happen after successful delivery? Choose reply for the final requested deliverable, including when answering, summarizing or citing its contents in chat. Choose continue only if the user requested another action requiring tools after this workflow."
            },
            "max_rounds": {
                "type": "integer",
                "minimum": 1,
                "maximum": 48,
                "description": "Maximum per-item orchestration dispatches (defaults to driver value, typically 16)."
            },
            "concurrency": {
                "type": "integer",
                "minimum": 1,
                "maximum": 32,
                "description": "Maximum concurrent worker turns without a serial_group (defaults to the number of workflow items up to 24)."
            }
        }),
    )
}

pub(crate) fn ask_user_spec() -> ToolSpec {
    spec(
        "ask_user",
        "Ask the user one or more structured clarifying questions and wait for their answers.",
        &[],
        json!({
            "question": {
                "type": "string",
                "description": "Single question shorthand when asking one question."
            },
            "questions": {
                "type": "array",
                "description": "List of structured questions to present to the user.",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "question": { "type": "string" },
                        "options": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "multi_select": { "type": "boolean" }
                    },
                    "required": ["id", "question"]
                }
            }
        }),
    )
}

pub(crate) fn parse_user_questions(args: &Value) -> Result<Vec<UserQuestion>> {
    let obj = args
        .as_object()
        .ok_or_else(|| eyre!("ask_user arguments must be a JSON object"))?;
    if let Some(raw_questions) = obj.get("questions").filter(|v| !v.is_null()) {
        let items = raw_questions
            .as_array()
            .ok_or_else(|| eyre!("`questions` must be an array"))?;
        if items.is_empty() {
            bail!("`questions` must not be empty");
        }
        let mut parsed = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let item_obj = item
                .as_object()
                .ok_or_else(|| eyre!("each entry in `questions` must be an object"))?;
            let question = item_obj
                .get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| eyre!("each question requires a non-empty `question` string"))?
                .to_string();
            let id = parse_optional_id(item_obj.get("id"), idx + 1)?;
            let options = parse_question_options(item_obj.get("options"))?;
            let multi_select = parse_optional_bool(item_obj.get("multi_select"), "multi_select")?;
            parsed.push(UserQuestion {
                id,
                question,
                options,
                multi_select,
            });
        }
        return Ok(parsed);
    }
    if let Some(raw_question) = obj.get("question").filter(|v| !v.is_null()) {
        let question = raw_question
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| eyre!("`question` must be a non-empty string"))?
            .to_string();
        let id = parse_optional_id(obj.get("id"), 1)?;
        let options = parse_question_options(obj.get("options"))?;
        let multi_select = parse_optional_bool(obj.get("multi_select"), "multi_select")?;
        return Ok(vec![UserQuestion {
            id,
            question,
            options,
            multi_select,
        }]);
    }
    bail!("ask_user requires a non-empty `questions` array or `question` string")
}

fn parse_optional_id(value: Option<&Value>, index: usize) -> Result<String> {
    match value {
        None | Some(Value::Null) => Ok(format!("q{index}")),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(format!("q{index}"))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(_) => bail!("question `id` must be a string"),
    }
}

fn parse_question_options(value: Option<&Value>) -> Result<Vec<String>> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for entry in arr {
                let s = entry
                    .as_str()
                    .ok_or_else(|| eyre!("`options` entries must be strings"))?
                    .trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
            Ok(out)
        }
        Some(_) => bail!("`options` must be an array of strings"),
    }
}

fn parse_optional_bool(value: Option<&Value>, field: &str) -> Result<bool> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => bail!("`{field}` must be a boolean"),
    }
}

/// Polling an existing job may legitimately return the same status many times.
pub(crate) fn is_job_poll(call: &ToolCall) -> bool {
    call.name == "exec_command"
        && call
            .arguments
            .get("job_id")
            .and_then(Value::as_u64)
            .is_some()
        && call.arguments.get("cmd").is_none()
        && call.arguments.get("command").is_none()
        && call.arguments.get("cancel") != Some(&Value::Bool(true))
        && call.arguments.get("kill") != Some(&Value::Bool(true))
}

pub(crate) fn read_only(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "read_file" | "search") || is_job_poll(call)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn run(
    workspace: &Workspace,
    commands: &Commands,
    call: &ToolCall,
    confined: bool,
    images: bool,
) -> Result<Output> {
    run_with_policy(workspace, commands, call, confined, false, images).await
}

const MIN_EXEC_TIMEOUT_MS: u64 = 1_000;

fn parse_ms_arg(args: &Value, key: &str) -> Result<Option<u64>> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(ms) = val.as_u64() {
        return Ok(Some(ms));
    }
    if let Some(raw) = val.as_str()
        && let Ok(ms) = raw.trim().parse::<u64>()
    {
        return Ok(Some(ms));
    }
    bail!("{key} must be a non-negative integer in milliseconds");
}

pub(crate) async fn run_with_policy(
    workspace: &Workspace,
    commands: &Commands,
    call: &ToolCall,
    confined: bool,
    unrestricted_host: bool,
    images: bool,
) -> Result<Output> {
    let args = &call.arguments;
    if call.name == "exec_command" {
        let cancel_job = args.get("cancel") == Some(&Value::Bool(true))
            || args.get("kill") == Some(&Value::Bool(true));

        let (text, error) = if let Some(job_id) = args.get("job_id") {
            let id = job_id
                .as_u64()
                .ok_or_else(|| eyre!("job_id must be a non-negative integer"))?;
            if args.get("cmd").is_some_and(|v| !v.is_null())
                || args.get("command").is_some_and(|v| !v.is_null())
            {
                bail!(
                    "cannot pass both job_id and cmd; omit cmd to poll or cancel job_id={id}, or omit job_id to start a new command"
                );
            }
            if cancel_job {
                commands.stop_job(id).await?
            } else {
                let wait = parse_ms_arg(args, "yield_time_ms")?
                    .or(parse_ms_arg(args, "timeout_ms")?)
                    .map(Duration::from_millis)
                    .unwrap_or(DEFAULT_WAIT)
                    .min(MAX_WAIT);
                commands.poll(id, wait).await?
            }
        } else {
            if cancel_job {
                bail!("cancel=true requires job_id");
            }
            let cmd = args["cmd"]
                .as_str()
                .or_else(|| args["command"].as_str())
                .ok_or_else(|| eyre!("cmd is required"))?;
            let yield_arg = parse_ms_arg(args, "yield_time_ms")?;
            let timeout_arg = parse_ms_arg(args, "timeout_ms")?;
            if let Some(ms) = timeout_arg
                && ms < MIN_EXEC_TIMEOUT_MS
            {
                if ms == 0 {
                    bail!(
                        "timeout_ms=0 is below the {MIN_EXEC_TIMEOUT_MS} ms (1s) minimum — units are milliseconds; pass at least {MIN_EXEC_TIMEOUT_MS} (e.g. 60000 for 60s)"
                    );
                }
                let suggested = ms.saturating_mul(1_000);
                bail!(
                    "timeout_ms={ms} is below the {MIN_EXEC_TIMEOUT_MS} ms (1s) minimum — units are milliseconds; if you meant {ms} seconds, pass timeout_ms={suggested}"
                );
            }
            if let (Some(timeout_ms), Some(yield_ms)) = (timeout_arg, yield_arg)
                && timeout_ms < yield_ms
            {
                bail!(
                    "timeout_ms={timeout_ms} cannot be less than yield_time_ms={yield_ms} (both are in milliseconds; e.g. 60000 for 60s)"
                );
            }
            let raw_cwd = args["cwd"]
                .as_str()
                .or_else(|| args["workdir"].as_str())
                .unwrap_or(".");
            let confine_cwd = confined || !unrestricted_host;
            let cwd = resolve_exec_cwd(workspace, raw_cwd, confine_cwd)?;
            let background = args["background"].as_bool().unwrap_or(false);
            let deadline = timeout_arg
                .map(|ms| Duration::from_millis(ms).min(MAX_DEADLINE))
                .unwrap_or(DEFAULT_DEADLINE);
            let wait = if let Some(yield_ms) = yield_arg
                && timeout_arg != Some(yield_ms)
            {
                Duration::from_millis(yield_ms).min(MAX_WAIT)
            } else if timeout_arg.is_some() {
                if deadline <= MAX_WAIT {
                    // Wait slightly past deadline so the process-group kill & reap finishes
                    // cleanly and reports `Exit: time limit exceeded` rather than racing into yield.
                    deadline.saturating_add(Duration::from_secs(3))
                } else {
                    MAX_WAIT
                }
            } else {
                DEFAULT_WAIT
            };
            commands
                .exec_with_policy(
                    cmd,
                    workspace.root(),
                    &cwd,
                    confined,
                    unrestricted_host,
                    wait,
                    deadline,
                    background,
                )
                .await?
        };
        let mut output = Output::text(text);
        output.is_error = error;
        return Ok(output);
    }
    let deadline = Instant::now() + fs_pool::TIMEOUT;
    let workspace = workspace.clone();
    let args = args.clone();
    let name = call.name.clone();
    let pool = fs_pool::global()?;
    pool.run(deadline, move |operation| {
        let workspace = workspace.with_operation(operation);
        let args = &args;
        let path = args["path"].as_str().or_else(|| args["file_path"].as_str());
        match name.as_str() {
            "read_file" => read_file(
                &workspace,
                args,
                path.ok_or_else(|| eyre!("path is required"))?,
                confined,
                images,
            ),
            "write_file" => {
                let path = path.ok_or_else(|| eyre!("path is required"))?;
                let content = string(args, "content")?;
                workspace.locate(Path::new(path), confined)?.write(
                    content.as_bytes(),
                    true,
                    false,
                )?;
                Ok(Output::text(format!("Wrote {path}")))
            }
            "edit_file" => edit_file(
                &workspace,
                args,
                path.ok_or_else(|| eyre!("path is required"))?,
                confined,
            ),
            "apply_patch" => {
                let body = args["patch"]
                    .as_str()
                    .or_else(|| args["diff"].as_str())
                    .or_else(|| args["input"].as_str())
                    .ok_or_else(|| eyre!("patch is required"))?;
                Ok(Output::text(patch::apply(
                    &workspace, path, body, confined,
                )?))
            }
            "search" => search(&workspace, args, path, confined),
            _ => Err(eyre!("unknown tool: {name}")),
        }
    })
    .await
}

fn resolve_exec_cwd(
    workspace: &Workspace,
    raw_cwd: &str,
    confine_cwd: bool,
) -> Result<std::path::PathBuf> {
    let candidate = if raw_cwd.is_empty() {
        workspace.root().to_path_buf()
    } else {
        workspace.root().join(raw_cwd)
    };
    let cwd = candidate
        .canonicalize()
        .map_err(|error| eyre!("invalid cwd {raw_cwd}: {error}"))?;
    if confine_cwd && !cwd.starts_with(workspace.root()) {
        bail!("cwd must stay inside the workspace");
    }
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {raw_cwd}");
    }
    Ok(cwd)
}

struct EditSpec {
    old: String,
    new: String,
    replace_all: bool,
}

fn parse_edit_entry(obj: &Value, default_replace_all: bool, idx: usize) -> Result<EditSpec> {
    let old = obj["old_string"]
        .as_str()
        .or_else(|| obj["oldText"].as_str())
        .ok_or_else(|| eyre!("edit #{idx}: old_string is required"))?;
    let new = obj["new_string"]
        .as_str()
        .or_else(|| obj["newText"].as_str())
        .ok_or_else(|| eyre!("edit #{idx}: new_string is required"))?;
    if old.is_empty() {
        bail!("edit #{idx}: old_string must be nonempty");
    }
    let replace_all = obj["replace_all"].as_bool().unwrap_or(default_replace_all);
    Ok(EditSpec {
        old: old.to_owned(),
        new: new.to_owned(),
        replace_all,
    })
}

fn parse_edits(args: &Value) -> Result<Vec<EditSpec>> {
    let default_replace_all = args["replace_all"].as_bool().unwrap_or(false);
    if let Some(raw_edits) = args.get("edits").filter(|v| !v.is_null()) {
        let owned;
        let resolved = if let Some(s) = raw_edits.as_str() {
            owned = serde_json::from_str::<Value>(s)
                .map_err(|e| eyre!("invalid JSON in edits string: {e}"))?;
            &owned
        } else {
            raw_edits
        };
        let items: Vec<&Value> = if let Some(arr) = resolved.as_array() {
            arr.iter().collect()
        } else if resolved.is_object() {
            vec![resolved]
        } else {
            bail!("edits must be a non-empty array of {{old_string, new_string}} objects");
        };
        if items.is_empty() {
            bail!("edits array must not be empty");
        }
        return items
            .into_iter()
            .enumerate()
            .map(|(i, item)| parse_edit_entry(item, default_replace_all, i + 1))
            .collect();
    }
    let old = args["old_string"]
        .as_str()
        .or_else(|| args["oldText"].as_str())
        .ok_or_else(|| eyre!("old_string is required"))?;
    let new = args["new_string"]
        .as_str()
        .or_else(|| args["newText"].as_str())
        .ok_or_else(|| eyre!("new_string is required"))?;
    if old.is_empty() {
        bail!("old_string must be nonempty");
    }
    Ok(vec![EditSpec {
        old: old.to_owned(),
        new: new.to_owned(),
        replace_all: default_replace_all,
    }])
}

fn edit_file(workspace: &Workspace, args: &Value, path: &str, confined: bool) -> Result<Output> {
    const MAX_EDITED_FILE_BYTES: usize = 8 * 1024 * 1024;
    let edits = parse_edits(args)?;
    let file = workspace.locate(Path::new(path), confined)?;
    let original = file.text()?;
    let uses_crlf = original.contains("\r\n");
    let pure_crlf = uses_crlf && !original.replace("\r\n", "").contains('\n');
    let mut working = original.clone();
    let mut total_replacements = 0usize;
    let edit_count = edits.len();

    for (idx, spec) in edits.into_iter().enumerate() {
        let mut old = spec.old;
        let mut new = spec.new;
        // For pure-CRLF files, normalize both `old` and `new` via CRLF->LF->CRLF so
        // LF-only OR mixed-ending inputs (e.g. `"A\r\nB\nC"`) never inject bare LF or orphan CR.
        if pure_crlf {
            if old.contains('\n') {
                old = old.replace("\r\n", "\n").replace('\n', "\r\n");
            }
            if new.contains('\n') {
                new = new.replace("\r\n", "\n").replace('\n', "\r\n");
            }
        }
        let mut count = working.matches(&old).count();
        // For mixed-line-ending files containing CRLF, fall back to CRLF matching only if literal fails.
        if count == 0 && uses_crlf && !pure_crlf && !old.contains("\r\n") && old.contains('\n') {
            let crlf_old = old.replace('\n', "\r\n");
            let crlf_count = working.matches(&crlf_old).count();
            if crlf_count > 0 {
                old = crlf_old;
                if !new.contains("\r\n") {
                    new = new.replace('\n', "\r\n");
                }
                count = crlf_count;
            }
        }
        if count == 0 {
            if edit_count == 1 {
                bail!("old_string does not match {path}");
            }
            bail!("edit #{} old_string does not match {path}", idx + 1);
        }
        if count > 1 && !spec.replace_all {
            if edit_count == 1 {
                bail!("old_string has {count} matches; provide more context or replace_all");
            }
            bail!(
                "edit #{} old_string has {count} matches; provide more context or replace_all",
                idx + 1
            );
        }
        if old == new {
            if edit_count == 1 {
                bail!("no changes: old_string and new_string are identical");
            }
            bail!("edit #{}: old_string and new_string are identical", idx + 1);
        }
        let next_len = working
            .len()
            .checked_sub(old.len().saturating_mul(count))
            .and_then(|base| base.checked_add(new.len().saturating_mul(count)));
        if next_len.is_none_or(|n| n > MAX_EDITED_FILE_BYTES) {
            bail!("edited file would exceed 8 MiB limit");
        }
        working = working.replace(&old, &new);
        total_replacements += count;
    }

    if working == original {
        bail!("no changes applied to {path}");
    }
    file.write(working.as_bytes(), false, false)?;
    if edit_count == 1 {
        Ok(Output::text(format!(
            "Replaced {total_replacements} match(es) in {path}"
        )))
    } else {
        Ok(Output::text(format!(
            "Replaced {total_replacements} match(es) across {edit_count} edits in {path}"
        )))
    }
}

fn string<'a>(args: &'a Value, field: &str) -> Result<&'a str> {
    args[field]
        .as_str()
        .ok_or_else(|| eyre!("{field} is required"))
}

fn read_file(
    workspace: &Workspace,
    args: &Value,
    path: &str,
    confined: bool,
    images: bool,
) -> Result<Output> {
    let file = workspace.locate_read(Path::new(path), confined)?;
    if file.is_dir()? {
        return Ok(Output::text(file.list()?));
    }
    let bytes = file.read()?;
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    };
    if let Some(media_type) = mime {
        let mut output = Output::text(format!(
            "Image file {path} ({media_type}). Inspect it with Python/PIL or OCR if it is not shown."
        ));
        if images && bytes.len() <= 5 * 1024 * 1024 {
            output.content.push(Block::Image {
                media_type: media_type.into(),
                data: STANDARD.encode(bytes),
            });
        }
        return Ok(output);
    }
    if bytes.contains(&0) {
        return Ok(Output::text(format!(
            "Binary file {path}; inspect it with a suitable shell tool."
        )));
    }
    let text = String::from_utf8_lossy(&bytes);
    let total_lines = text.lines().count();
    let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize - 1;
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_READ_LIMIT)
        .clamp(1, 2000) as usize;
    if total_lines > 0 && offset >= total_lines {
        return Ok(Output::text(format!(
            "[offset {} is past end of file ({total_lines} lines total)]\n",
            offset + 1
        )));
    }
    // Count only complete contiguous lines that fit within `READ_BYTE_BUDGET` so
    // `Output::text` never middle-truncates a page and leaves an invisible gap.
    let mut out = String::new();
    let mut shown = 0usize;
    let mut byte_capped = false;
    for (i, line) in text.lines().enumerate().skip(offset).take(limit) {
        let formatted = format!("{:>5} | {line}\n", i + 1);
        if shown > 0 && out.len() + formatted.len() > READ_BYTE_BUDGET {
            byte_capped = true;
            break;
        }
        if formatted.len() > READ_BYTE_BUDGET {
            let prefix_len = READ_BYTE_BUDGET.saturating_sub(96);
            let cut = formatted.floor_char_boundary(prefix_len);
            out.push_str(&formatted[..cut]);
            out.push_str(&format!(
                "… [line {} truncated from {} bytes]\n",
                i + 1,
                line.len()
            ));
            shown = 1;
            byte_capped = true;
            break;
        }
        out.push_str(&formatted);
        shown += 1;
    }
    let shown_end = offset + shown;
    if shown_end < total_lines {
        let cap_note = if byte_capped { " (byte budget)" } else { "" };
        out.push_str(&format!(
            "[Showing lines {}-{shown_end} of {total_lines}{cap_note}; use offset={} to read more]\n",
            offset + 1,
            shown_end + 1
        ));
    }
    Ok(Output::text(out))
}

fn match_centered_excerpt(
    line: &str,
    match_start: usize,
    match_end: usize,
    max_bytes: usize,
) -> String {
    if line.len() <= max_bytes {
        return line.to_owned();
    }
    let half = max_bytes / 2;
    let center = match_start.saturating_add(match_end.saturating_sub(match_start) / 2);
    let raw_start = center.saturating_sub(half);
    let start = line.ceil_char_boundary(raw_start.min(match_start));
    let raw_end = start.saturating_add(max_bytes).min(line.len());
    let end = line.floor_char_boundary(raw_end);
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < line.len() { "…" } else { "" };
    format!("{prefix}{}{suffix}", &line[start..end])
}

fn search(
    workspace: &Workspace,
    args: &Value,
    path: Option<&str>,
    confined: bool,
) -> Result<Output> {
    let path = Path::new(path.unwrap_or("."));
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
        bail!("search path is outside the workspace");
    }
    let glob = args["glob"]
        .as_str()
        .map(|pattern| Glob::new(pattern).map(|glob| glob.compile_matcher()))
        .transpose()?;
    let pattern = args["pattern"]
        .as_str()
        .map(|pattern| {
            if args["literal"] == true {
                Regex::new(&regex::escape(pattern))
            } else {
                Regex::new(pattern)
            }
        })
        .transpose()?;
    let limit = args["limit"].as_u64().unwrap_or(80).clamp(1, 400) as usize;
    const MAX_WALK_ENTRIES: usize = 20_000;
    const SEARCH_BYTE_BUDGET: usize = OUTPUT_LIMIT - 256;
    let mut output = Vec::new();
    let mut bytes = 0usize;
    let mut scanned_files = 0usize;
    let mut skipped_files = 0usize;
    let mut truncated_reason: Option<&'static str> = None;
    let mut walker = ignore::WalkBuilder::new(&root);
    walker
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .follow_links(false)
        .filter_entry(|e| e.file_name() != ".git");
    for (walked, entry) in walker.build().enumerate() {
        if walked >= MAX_WALK_ENTRIES {
            truncated_reason = Some("entry walk cap");
            break;
        }
        let Ok(entry) = entry else {
            skipped_files += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|e| e.is_file()) {
            continue;
        }
        let relative = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        if glob.as_ref().is_some_and(|glob| !glob.is_match(relative)) {
            continue;
        }
        let display = entry
            .path()
            .strip_prefix(workspace.root())
            .unwrap_or(entry.path())
            .display();
        if let Some(pattern) = &pattern {
            let Ok(file) = workspace.locate_read(entry.path(), confined) else {
                skipped_files += 1;
                continue;
            };
            let Ok(content) = file.text() else {
                skipped_files += 1;
                continue;
            };
            scanned_files += 1;
            for (index, line) in content.lines().enumerate() {
                if let Some(m) = pattern.find(line) {
                    if output.len() >= limit {
                        truncated_reason = Some("match limit");
                        break;
                    }
                    let excerpt = match_centered_excerpt(line, m.start(), m.end(), 1200);
                    let formatted = if m.start() >= 1200 {
                        let col = line[..m.start()].chars().count() + 1;
                        format!("{display}:{}:{col}:{}", index + 1, excerpt)
                    } else {
                        format!("{display}:{}:{}", index + 1, excerpt)
                    };
                    let add_bytes = formatted.len() + usize::from(!output.is_empty());
                    if bytes + add_bytes > SEARCH_BYTE_BUDGET && !output.is_empty() {
                        truncated_reason = Some("output size limit");
                        break;
                    }
                    bytes += add_bytes;
                    output.push(formatted);
                }
            }
        } else {
            scanned_files += 1;
            if output.len() >= limit {
                truncated_reason = Some("match limit");
                break;
            }
            let path = display.to_string();
            let add_bytes = path.len() + usize::from(!output.is_empty());
            if bytes + add_bytes > SEARCH_BYTE_BUDGET && !output.is_empty() {
                truncated_reason = Some("output size limit");
                break;
            }
            bytes += add_bytes;
            output.push(path);
        }
        if truncated_reason.is_some() {
            break;
        }
    }
    if output.is_empty() {
        if truncated_reason.is_none() && skipped_files == 0 {
            return Ok(Output::text("No matches"));
        }
        let mut details = Vec::new();
        if let Some(reason) = truncated_reason {
            details.push(format!("stopped at {reason}"));
        }
        if skipped_files > 0 {
            details.push(format!(
                "skipped {skipped_files} unreadable/oversized/non-UTF-8 file(s)"
            ));
        }
        return Ok(Output::text(format!(
            "No matches found in {scanned_files} scanned file(s) [incomplete scan: {}; narrow `path` or `glob`]",
            details.join("; ")
        )));
    }
    let mut joined = output.join("\n");
    if truncated_reason.is_some() || skipped_files > 0 {
        let mut notes = Vec::new();
        if let Some(reason) = truncated_reason {
            notes.push(format!("truncated at {} item(s) ({reason})", output.len()));
        }
        if skipped_files > 0 {
            notes.push(format!(
                "skipped {skipped_files} unreadable/oversized/non-UTF-8 file(s)"
            ));
        }
        joined.push_str(&format!(
            "\n[Results {}; narrow `path`/`glob` or increase `limit` (max 400)]",
            notes.join("; ")
        ));
    }
    Ok(Output::text(joined))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_call(arguments: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: "exec_command".into(),
            arguments,
            signature: None,
            invalid_arguments: false,
        }
    }

    #[test]
    fn exec_command_read_only_rejects_null_job_id_and_cmd_smuggling() {
        assert!(read_only(&exec_call(json!({"job_id": 1}))));
        assert!(read_only(&exec_call(
            json!({"job_id": 0, "yield_time_ms": 500})
        )));
        assert!(!read_only(&exec_call(
            json!({"job_id": null, "cmd": "echo pwn"})
        )));
        assert!(!read_only(&exec_call(json!({"job_id": null}))));
        assert!(!read_only(&exec_call(
            json!({"job_id": "1", "cmd": "echo pwn"})
        )));
        assert!(!read_only(&exec_call(json!({"job_id": -1}))));
        assert!(!read_only(&exec_call(
            json!({"job_id": 1, "cmd": "echo pwn"})
        )));
        assert!(!read_only(&exec_call(
            json!({"job_id": 1, "command": "echo pwn"})
        )));
        assert!(!read_only(&exec_call(json!({"job_id": 1, "cancel": true}))));
        assert!(!read_only(&exec_call(json!({"job_id": 1, "kill": true}))));
        assert!(!read_only(&exec_call(json!({"cmd": "ls"}))));
    }

    #[tokio::test]
    async fn exec_command_rejects_ambiguous_job_id_with_cmd_and_supports_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();

        let err = run(
            &workspace,
            &commands,
            &exec_call(json!({"job_id": 1, "cmd": "echo hi"})),
            false,
            false,
        )
        .await
        .err()
        .expect("passing both job_id and cmd must fail loudly");
        assert!(
            err.to_string().contains("cannot pass both job_id and cmd"),
            "{err}"
        );

        let started = run(
            &workspace,
            &commands,
            &exec_call(json!({"cmd": "sleep 30", "background": true})),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!started.is_error);
        let stopped = run(
            &workspace,
            &commands,
            &exec_call(
                json!({"job_id": 1, "cancel": true, "timeout_ms": -1, "yield_time_ms": "bad"}),
            ),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!stopped.is_error);
        let Block::Text { text } = &stopped.content[0] else {
            panic!("expected text block");
        };
        assert!(text.contains("Stopped job 1"), "{text}");
    }

    #[tokio::test]
    async fn apply_patch_accepts_input_alias_and_read_search_report_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        let body: String = (1..=15).map(|i| format!("line-{i}\n")).collect();
        std::fs::write(&file, &body).unwrap();
        for i in 0..6 {
            std::fs::write(dir.path().join(format!("m{i}.txt")), "needle\n").unwrap();
        }
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();

        // 1. `apply_patch` accepts Codex-style `input` parameter alias.
        let patch_call = ToolCall {
            id: "p1".into(),
            name: "apply_patch".into(),
            arguments: json!({
                "input": "*** Begin Patch\n*** Update File: sample.txt\n@@\n line-1\n-line-2\n+line-2-patched\n line-3\n*** End Patch"
            }),
            signature: None,
            invalid_arguments: false,
        };
        let patched = run(&workspace, &commands, &patch_call, false, false)
            .await
            .unwrap();
        assert!(!patched.is_error);
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("line-2-patched")
        );

        // 2. `read_file` appends pagination footer when truncated and notifies past-EOF offset.
        let read_call = ToolCall {
            id: "r1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "sample.txt", "offset": 1, "limit": 5}),
            signature: None,
            invalid_arguments: false,
        };
        let read_out = run(&workspace, &commands, &read_call, false, false)
            .await
            .unwrap();
        let Block::Text { text } = &read_out.content[0] else {
            panic!("expected text");
        };
        assert!(
            text.contains("[Showing lines 1-5 of 15; use offset=6 to read more]"),
            "{text}"
        );

        let eof_call = ToolCall {
            id: "r2".into(),
            name: "read_file".into(),
            arguments: json!({"path": "sample.txt", "offset": 99, "limit": 5}),
            signature: None,
            invalid_arguments: false,
        };
        let eof_out = run(&workspace, &commands, &eof_call, false, false)
            .await
            .unwrap();
        let Block::Text { text } = &eof_out.content[0] else {
            panic!("expected text");
        };
        assert!(text.contains("past end of file (15 lines total)"), "{text}");

        // 3. `search` appends truncation notice when hitting match limit.
        let search_call = ToolCall {
            id: "s1".into(),
            name: "search".into(),
            arguments: json!({"pattern": "needle", "limit": 3}),
            signature: None,
            invalid_arguments: false,
        };
        let search_out = run(&workspace, &commands, &search_call, false, false)
            .await
            .unwrap();
        let Block::Text { text } = &search_out.content[0] else {
            panic!("expected text");
        };
        assert!(
            text.contains("[Results truncated at 3 item(s) (match limit)"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn exec_command_rejects_non_integer_job_id_instead_of_running_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();
        let marker = dir.path().join("pwned");

        for bad_args in [
            json!({"job_id": null, "cmd": format!("touch '{}'", marker.display())}),
            json!({"job_id": "1", "cmd": format!("touch '{}'", marker.display())}),
            json!({"job_id": -1, "cmd": format!("touch '{}'", marker.display())}),
        ] {
            let err = run(&workspace, &commands, &exec_call(bad_args), true, false)
                .await
                .err()
                .expect("expected invalid job_id to error");
            assert!(
                err.to_string()
                    .contains("job_id must be a non-negative integer"),
                "unexpected error: {err}"
            );
            assert!(!marker.exists());
        }
    }

    #[tokio::test]
    async fn exec_command_confines_cwd_and_workdir_inside_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape_link")).unwrap();

        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();

        for bad_args in [
            json!({"cmd": "pwd", "cwd": "/tmp"}),
            json!({"cmd": "pwd", "workdir": "/tmp"}),
            json!({"cmd": "pwd", "cwd": ".."}),
            json!({"cmd": "pwd", "cwd": "sub/../.."}),
            json!({"cmd": "pwd", "cwd": outside.path().to_string_lossy()}),
            #[cfg(unix)]
            json!({"cmd": "pwd", "cwd": "escape_link"}),
        ] {
            for confined in [true, false] {
                let err = run(
                    &workspace,
                    &commands,
                    &exec_call(bad_args.clone()),
                    confined,
                    false,
                )
                .await
                .err()
                .expect("expected escaping cwd to be rejected");
                assert!(
                    err.to_string()
                        .contains("cwd must stay inside the workspace"),
                    "unexpected error for {bad_args} (confined={confined}): {err}"
                );
            }
        }

        // Valid subdirectory inside workspace succeeds (always with sandbox=false, and with
        // sandbox=true when an OS sandbox backend is available for this test binary).
        let out = run(
            &workspace,
            &commands,
            &exec_call(json!({"cmd": "pwd", "cwd": "sub"})),
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!out.is_error);
        if crate::sandbox::active_mode(true) != crate::sandbox::SandboxMode::Unavailable {
            let out_sandboxed = run(
                &workspace,
                &commands,
                &exec_call(json!({"cmd": "pwd", "cwd": "sub"})),
                true,
                false,
            )
            .await
            .unwrap();
            assert!(!out_sandboxed.is_error);
        }
    }

    #[test]
    fn parse_user_questions_supports_structured_list_shorthand_and_rejects_invalid() {
        let structured = parse_user_questions(&json!({
            "questions": [
                {
                    "id": "env",
                    "question": "Which environment?",
                    "options": ["staging", "production"],
                    "multi_select": false
                },
                {
                    "id": "checks",
                    "question": "Which checks to run?",
                    "options": ["unit", "lint"],
                    "multi_select": true
                }
            ]
        }))
        .unwrap();
        assert_eq!(structured.len(), 2);
        assert_eq!(structured[0].id, "env");
        assert_eq!(structured[0].options, vec!["staging", "production"]);
        assert!(!structured[0].multi_select);
        assert_eq!(structured[1].id, "checks");
        assert!(structured[1].multi_select);

        let shorthand = parse_user_questions(&json!({
            "question": "Proceed with migration?",
            "options": ["Yes", "No"]
        }))
        .unwrap();
        assert_eq!(
            shorthand,
            vec![UserQuestion {
                id: "q1".into(),
                question: "Proceed with migration?".into(),
                options: vec!["Yes".into(), "No".into()],
                multi_select: false,
            }]
        );

        for invalid in [
            json!({}),
            json!({"questions": []}),
            json!({"questions": "not-an-array"}),
            json!({"questions": [{"id": "q1", "question": "  "}]}),
            json!({"questions": [{"id": 123, "question": "bad id"}]}),
            json!({"questions": [{"id": "q1", "question": "ok", "options": [1]}]}),
            json!({"questions": [{"id": "q1", "question": "ok", "multi_select": "yes"}]}),
            json!({"question": "   "}),
        ] {
            assert!(
                parse_user_questions(&invalid).is_err(),
                "expected error for {invalid}"
            );
        }
    }

    #[tokio::test]
    async fn edit_file_multi_edits_crlf_atomicity_and_unrestricted_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = dir.path().join("code.rs");
        std::fs::write(&file, "fn alpha() {}\r\nfn beta() {}\r\nfn gamma() {}\r\n").unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();

        // 1. Atomic multi-edit with CRLF preservation and oldText/newText aliases.
        let batch_edit = ToolCall {
            id: "e1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "code.rs",
                "edits": [
                    {"old_string": "fn alpha() {}\nfn beta() {}", "new_string": "fn alpha() { 1 }\nfn beta() { 2 }"},
                    {"oldText": "fn gamma() {}", "newText": "fn gamma() { 3 }"}
                ]
            }),
            signature: None,
            invalid_arguments: false,
        };
        let out = run(&workspace, &commands, &batch_edit, true, false)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn alpha() { 1 }\r\nfn beta() { 2 }\r\nfn gamma() { 3 }\r\n"
        );

        // 1b. Pure-CRLF file normalizes LF inside `new_string` even when `old_string` has no LF,
        // and strips `\r\n` cleanly when `old_string` starts with `\n`.
        let crlf_single = ToolCall {
            id: "e1b".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "code.rs",
                "edits": [
                    {"old_string": "fn alpha() { 1 }", "new_string": "fn alpha() { 1 }\nfn extra() {}"},
                    {"old_string": "\nfn gamma() { 3 }", "new_string": ""}
                ]
            }),
            signature: None,
            invalid_arguments: false,
        };
        run(&workspace, &commands, &crlf_single, true, false)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn alpha() { 1 }\r\nfn extra() {}\r\nfn beta() { 2 }\r\n"
        );

        // 2. Failed second edit leaves file untouched (atomic).
        let failing_edit = ToolCall {
            id: "e2".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "code.rs",
                "edits": r#"[{"old_string":"fn alpha() { 1 }","new_string":"CHANGED"},{"old_string":"NO_SUCH","new_string":"X"}]"#
            }),
            signature: None,
            invalid_arguments: false,
        };
        assert!(
            run(&workspace, &commands, &failing_edit, true, false)
                .await
                .is_err()
        );
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("fn alpha() { 1 }")
        );

        // 3. No-op edit is rejected instead of claiming success.
        let noop = ToolCall {
            id: "e3".into(),
            name: "edit_file".into(),
            arguments: json!({"path": "code.rs", "old_string": "fn beta() { 2 }", "new_string": "fn beta() { 2 }"}),
            signature: None,
            invalid_arguments: false,
        };
        assert!(
            run(&workspace, &commands, &noop, true, false)
                .await
                .is_err()
        );

        // 4. External `cwd` allowed ONLY under explicit CLI unrestricted_host (sandbox=false, unrestricted=true).
        let ext_call = exec_call(json!({"cmd": "pwd", "cwd": outside.path().to_string_lossy()}));
        assert!(
            run_with_policy(&workspace, &commands, &ext_call, false, false, false)
                .await
                .is_err()
        );
        assert!(
            run_with_policy(&workspace, &commands, &ext_call, true, true, false)
                .await
                .is_err()
        );
        let ok = run_with_policy(&workspace, &commands, &ext_call, false, true, false)
            .await
            .unwrap();
        assert!(!ok.is_error);

        // 5. Pure-CRLF file edited with mixed CRLF+LF `new_string` stays 100% pure CRLF (no bare LF or orphan CR).
        let crlf_path = dir.path().join("win.txt");
        std::fs::write(&crlf_path, "A\r\nD\r\n").unwrap();
        let crlf_edit = ToolCall {
            id: "e5".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": "win.txt",
                "edits": [
                    {"old_string": "A", "new_string": "A\r\nB\nC"},
                    {"old_string": "\nD", "new_string": ""}
                ]
            }),
            signature: None,
            invalid_arguments: false,
        };
        run(&workspace, &commands, &crlf_edit, true, false)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&crlf_path).unwrap(), b"A\r\nB\r\nC\r\n");
    }

    #[tokio::test]
    async fn read_file_byte_accurate_pagination_and_search_centered_honest_scan() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();

        // 1. 600 lines * ~100 bytes = ~65KB -> byte-budget paging yields contiguous lines
        //    with ZERO `[… output shortened …]` hole, and following `offset=` reads all lines.
        let long_content: String = (1..=600)
            .map(|i| format!("L{i:04}: {}\n", "x".repeat(95)))
            .collect();
        std::fs::write(dir.path().join("many.txt"), &long_content).unwrap();

        let mut offset = 1u64;
        let mut collected_lines = Vec::new();
        loop {
            let call = ToolCall {
                id: "rf".into(),
                name: "read_file".into(),
                arguments: json!({"path": "many.txt", "offset": offset}),
                signature: None,
                invalid_arguments: false,
            };
            let out = run(&workspace, &commands, &call, true, false)
                .await
                .unwrap();
            let Block::Text { text } = &out.content[0] else {
                panic!("expected text");
            };
            assert!(
                !text.contains("[… output shortened …]"),
                "byte-accurate read_file must never middle-truncate"
            );
            let mut next_offset = None;
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("[Showing lines ") {
                    let after = rest.split("use offset=").nth(1).unwrap();
                    next_offset = Some(
                        after
                            .split_whitespace()
                            .next()
                            .unwrap()
                            .parse::<u64>()
                            .unwrap(),
                    );
                } else {
                    collected_lines.push(line.to_owned());
                }
            }
            match next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(collected_lines.len(), 600);
        assert!(collected_lines[0].contains("L0001:"));
        assert!(collected_lines[599].contains("L0600:"));

        // 2. Search centers matches past column 1200 and reports skipped non-UTF-8 files honestly.
        let wide_line = format!("{}NEEDLE_AT_5000{}\n", "a".repeat(5000), "b".repeat(500));
        std::fs::write(dir.path().join("wide.txt"), &wide_line).unwrap();
        std::fs::write(dir.path().join("bad.bin"), [0xffu8, 0xfe, 0x00, 0xfd]).unwrap();

        let s_hit = run(
            &workspace,
            &commands,
            &ToolCall {
                id: "s1".into(),
                name: "search".into(),
                arguments: json!({"pattern": "NEEDLE_AT_5000"}),
                signature: None,
                invalid_arguments: false,
            },
            true,
            false,
        )
        .await
        .unwrap();
        let Block::Text { text } = &s_hit.content[0] else {
            panic!("expected text");
        };
        assert!(
            text.contains("NEEDLE_AT_5000"),
            "match at col 5000 hidden: {text}"
        );
        assert!(text.contains("skipped 1"), "{text}");

        let s_miss = run(
            &workspace,
            &commands,
            &ToolCall {
                id: "s2".into(),
                name: "search".into(),
                arguments: json!({"pattern": "DOES_NOT_EXIST"}),
                signature: None,
                invalid_arguments: false,
            },
            true,
            false,
        )
        .await
        .unwrap();
        let Block::Text { text } = &s_miss.content[0] else {
            panic!("expected text");
        };
        assert!(
            text.contains("incomplete scan"),
            "skipped file disguised as clean miss: {text}"
        );
    }

    #[tokio::test]
    async fn exec_command_rejects_subsecond_and_inconsistent_timeout_ms_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::new(dir.path()).unwrap();
        let commands = Commands::default();
        let marker = dir.path().join("must_not_exist.txt");
        let cmd = format!("touch {}", marker.display());

        // Sub-second numeric and stringified timeouts fail fast before spawning.
        for (args, expected_fragment) in [
            (json!({"cmd": cmd, "timeout_ms": 0}), "timeout_ms=0"),
            (json!({"cmd": cmd, "timeout_ms": 45}), "timeout_ms=45000"),
            (json!({"cmd": cmd, "timeout_ms": 300}), "timeout_ms=300000"),
            (
                json!({"cmd": cmd, "timeout_ms": "300"}),
                "timeout_ms=300000",
            ),
            (
                json!({"cmd": cmd, "timeout_ms": -5}),
                "non-negative integer",
            ),
            (
                json!({"cmd": cmd, "timeout_ms": 2000, "yield_time_ms": 60000}),
                "cannot be less than yield_time_ms=60000",
            ),
        ] {
            let err = run(
                &workspace,
                &commands,
                &ToolCall {
                    id: "bad-timeout".into(),
                    name: "exec_command".into(),
                    arguments: args,
                    signature: None,
                    invalid_arguments: false,
                },
                false,
                false,
            )
            .await
            .err()
            .expect("expected timeout_ms validation error");
            assert!(
                err.to_string().contains(expected_fragment),
                "unexpected error for timeout guard: {err}"
            );
            assert!(
                !marker.exists(),
                "rejected timeout_ms must never spawn the command"
            );
        }

        // Valid millisecond timeout (>= 1000 ms) executes normally.
        let ok = run(
            &workspace,
            &commands,
            &ToolCall {
                id: "good-timeout".into(),
                name: "exec_command".into(),
                arguments: json!({"cmd": "echo ok_ms", "timeout_ms": 1500}),
                signature: None,
                invalid_arguments: false,
            },
            false,
            false,
        )
        .await
        .unwrap();
        assert!(!ok.is_error);
        let Block::Text { text } = &ok.content[0] else {
            panic!("expected text");
        };
        assert!(text.contains("ok_ms"), "got: {text}");
    }
}

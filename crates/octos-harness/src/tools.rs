use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use eyre::{Result, bail, eyre};
use globset::Glob;
use octos_llm::{Block, ToolCall, ToolSpec};
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::{
    UserQuestion, context,
    exec::{Commands, DEFAULT_DEADLINE, DEFAULT_WAIT, MAX_DEADLINE, MAX_WAIT},
    patch,
    workspace::Workspace,
};

const OUTPUT_LIMIT: usize = 24_000;
const MAX_CONCURRENT_FS_OPS: usize = 8;

fn fs_blocking_semaphore() -> Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(MAX_CONCURRENT_FS_OPS)))
        .clone()
}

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
            "Run a shell command in the workspace and wait for it to finish (default 60s, up to 600s). Combine related read-only checks into one command when practical. Use timeout_ms for a hard deadline, yield_time_ms to yield early with job_id, background=true for a long-running daemon, or job_id (optionally cancel=true) to poll/stop an existing job.",
            &[],
            json!({
                "cmd":string,"cwd":string,"yield_time_ms":int,"timeout_ms":int,"background":boolean,"job_id":int,"cancel":boolean
            }),
        ),
        spec(
            "read_file",
            "Read a UTF-8 file by line or list a directory. Large text is shortened. Use offset and limit to page.",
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
            "Replace one exact text match, or all matches with replace_all. Read the file first.",
            &["path", "old_string", "new_string"],
            json!({"path":string,"old_string":string,"new_string":string,"replace_all":boolean}),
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

pub(crate) fn workflow_run_spec(drivers: &[String]) -> ToolSpec {
    spec(
        "workflow_run",
        "Run a verified multi-role workflow driven by a connected MCP workflow driver (prepare -> parallel/serial isolated worker turns with host-enforced role identities and tool confinement -> finalize).",
        &["workflow", "input"],
        json!({
            "driver": {
                "type": "string",
                "description": format!(
                    "MCP server name exposing workflow_driver (available: {}; optional when only one driver is connected).",
                    drivers.join(", ")
                )
            },
            "workflow": {
                "type": "string",
                "description": "Workflow kind handled by the driver (as documented by the installed skill)."
            },
            "input": {
                "type": "object",
                "description": "Workflow-specific input payload passed to op=prepare."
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

pub(crate) fn read_only(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "read_file" | "search")
        || (call.name == "exec_command"
            && call
                .arguments
                .get("job_id")
                .and_then(Value::as_u64)
                .is_some()
            && call.arguments.get("cmd").is_none()
            && call.arguments.get("command").is_none()
            && call.arguments.get("cancel") != Some(&Value::Bool(true))
            && call.arguments.get("kill") != Some(&Value::Bool(true)))
}

pub(crate) async fn run(
    workspace: &Workspace,
    commands: &Commands,
    call: &ToolCall,
    confined: bool,
    images: bool,
) -> Result<Output> {
    let args = &call.arguments;
    if call.name == "exec_command" {
        let yield_arg = args.get("yield_time_ms").and_then(Value::as_u64);
        let timeout_arg = args.get("timeout_ms").and_then(Value::as_u64);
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
                let wait = yield_arg
                    .or(timeout_arg)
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
            let raw_cwd = args["cwd"]
                .as_str()
                .or_else(|| args["workdir"].as_str())
                .unwrap_or(".");
            let cwd = resolve_exec_cwd(workspace, raw_cwd)?;
            let background = args["background"].as_bool().unwrap_or(false);
            let deadline = timeout_arg
                .map(|ms| Duration::from_millis(ms.max(1)).min(MAX_DEADLINE))
                .unwrap_or(DEFAULT_DEADLINE);
            let wait = if let Some(yield_ms) = yield_arg {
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
                .exec(
                    cmd,
                    workspace.root(),
                    &cwd,
                    confined,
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
    let workspace = workspace.clone();
    let args = args.clone();
    let name = call.name.clone();
    let _permit = fs_blocking_semaphore()
        .acquire_owned()
        .await
        .map_err(|error| eyre!("filesystem worker pool unavailable: {error}"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = _permit;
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
            "edit_file" => {
                let path = path.ok_or_else(|| eyre!("path is required"))?;
                let old = string(args, "old_string")?;
                let new = string(args, "new_string")?;
                if old.is_empty() {
                    bail!("old_string must be nonempty");
                }
                let file = workspace.locate(Path::new(path), confined)?;
                let content = file.text()?;
                let count = content.matches(old).count();
                if count == 0 {
                    bail!("old_string does not match {path}");
                }
                if count > 1 && args["replace_all"] != true {
                    bail!("old_string has {count} matches; provide more context or replace_all");
                }
                file.write(content.replace(old, new).as_bytes(), false, false)?;
                Ok(Output::text(format!(
                    "Replaced {count} match(es) in {path}"
                )))
            }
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
    .await?
}

fn resolve_exec_cwd(workspace: &Workspace, raw_cwd: &str) -> Result<std::path::PathBuf> {
    let candidate = if raw_cwd.is_empty() {
        workspace.root().to_path_buf()
    } else {
        workspace.root().join(raw_cwd)
    };
    let cwd = candidate
        .canonicalize()
        .map_err(|error| eyre!("invalid cwd {raw_cwd}: {error}"))?;
    if !cwd.starts_with(workspace.root()) {
        bail!("cwd must stay inside the workspace");
    }
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {raw_cwd}");
    }
    Ok(cwd)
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
    let limit = args["limit"].as_u64().unwrap_or(400).clamp(1, 2000) as usize;
    if total_lines > 0 && offset >= total_lines {
        return Ok(Output::text(format!(
            "[offset {} is past end of file ({total_lines} lines total)]\n",
            offset + 1
        )));
    }
    let mut out = String::new();
    let mut shown = 0usize;
    for (i, line) in text.lines().enumerate().skip(offset).take(limit) {
        out.push_str(&format!("{:>5} | {line}\n", i + 1));
        shown += 1;
    }
    let shown_end = offset + shown;
    if shown_end < total_lines {
        out.push_str(&format!(
            "[Showing lines {}-{shown_end} of {total_lines}; use offset={} to read more]\n",
            offset + 1,
            shown_end + 1
        ));
    }
    Ok(Output::text(out))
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
    let mut output = Vec::new();
    let mut bytes = 0;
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
            let file = workspace.locate_read(entry.path(), confined)?;
            let Ok(content) = file.text() else {
                continue;
            };
            for (index, line) in content.lines().enumerate() {
                if pattern.is_match(line) {
                    if output.len() >= limit {
                        truncated_reason = Some("match limit");
                        break;
                    }
                    let line = format!("{display}:{}:{}", index + 1, context::shorten(line, 1200));
                    if bytes + line.len() > OUTPUT_LIMIT && !output.is_empty() {
                        truncated_reason = Some("output size limit");
                        break;
                    }
                    bytes += line.len();
                    output.push(line);
                }
            }
        } else {
            if output.len() >= limit {
                truncated_reason = Some("match limit");
                break;
            }
            let path = display.to_string();
            if bytes + path.len() > OUTPUT_LIMIT && !output.is_empty() {
                truncated_reason = Some("output size limit");
                break;
            }
            bytes += path.len();
            output.push(path);
        }
        if truncated_reason.is_some() {
            break;
        }
    }
    if output.is_empty() {
        return Ok(Output::text("No matches"));
    }
    let mut joined = output.join("\n");
    if let Some(reason) = truncated_reason {
        joined.push_str(&format!(
            "\n[Results truncated at {} item(s) ({reason}); narrow `path`/`glob` or increase `limit` (max 400)]",
            output.len()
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
            &exec_call(json!({"job_id": 1, "cancel": true})),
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
}

use std::{path::Path, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use eyre::{Result, bail, eyre};
use globset::Glob;
use octos_llm::{Block, ToolCall, ToolSpec};
use regex::Regex;
use serde_json::{Value, json};

use crate::{context, exec::Commands, patch, workspace::Workspace};

const OUTPUT_LIMIT: usize = 24_000;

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
            "Run a shell command in the workspace. The command keeps running after yield_time_ms; poll using job_id. Use background for a long-running process.",
            &[],
            json!({
                "cmd":string,"cwd":string,"yield_time_ms":int,"timeout_ms":int,"background":boolean,"job_id":int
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
        tools.push(spec("subagent", "Delegate a focused task to a separate model context in this workspace. It runs synchronously and returns a concise result.", &["task"], json!({"task":string})));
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

pub(crate) fn read_only(call: &ToolCall) -> bool {
    matches!(call.name.as_str(), "read_file" | "search")
        || (call.name == "exec_command"
            && call
                .arguments
                .get("job_id")
                .and_then(Value::as_u64)
                .is_some()
            && call.arguments.get("cmd").is_none()
            && call.arguments.get("command").is_none())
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
        let wait = Duration::from_millis(
            args["yield_time_ms"]
                .as_u64()
                .or_else(|| args["timeout_ms"].as_u64())
                .unwrap_or(10_000)
                .min(120_000),
        );
        let (text, error) = if let Some(job_id) = args.get("job_id") {
            let id = job_id
                .as_u64()
                .ok_or_else(|| eyre!("job_id must be a non-negative integer"))?;
            commands.poll(id, wait).await?
        } else {
            let cmd = args["cmd"]
                .as_str()
                .or_else(|| args["command"].as_str())
                .ok_or_else(|| eyre!("cmd is required"))?;
            let raw_cwd = args["cwd"]
                .as_str()
                .or_else(|| args["workdir"].as_str())
                .unwrap_or(".");
            let cwd = resolve_exec_cwd(workspace, raw_cwd)?;
            commands
                .exec(
                    cmd,
                    workspace.root(),
                    &cwd,
                    confined,
                    wait,
                    args["background"].as_bool().unwrap_or(false),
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
    tokio::task::spawn_blocking(move || {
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
    let file = workspace.locate(Path::new(path), confined)?;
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
        if images && bytes.len() <= 3 * 1024 * 1024 {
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
    let offset = args["offset"].as_u64().unwrap_or(1).max(1) as usize - 1;
    let limit = args["limit"].as_u64().unwrap_or(400).clamp(1, 2000) as usize;
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset).take(limit) {
        out.push_str(&format!("{:>5} | {line}\n", i + 1));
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
    let root = workspace.root().join(path).canonicalize()?;
    if confined && !root.starts_with(workspace.root()) {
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
    let mut output = Vec::new();
    let mut bytes = 0;
    let mut walker = ignore::WalkBuilder::new(&root);
    walker
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .follow_links(false)
        .filter_entry(|e| e.file_name() != ".git");
    for entry in walker.build().take(20_000).flatten() {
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
            let file = workspace.locate(entry.path(), confined)?;
            let Ok(content) = file.text() else {
                continue;
            };
            for (index, line) in content.lines().enumerate() {
                if pattern.is_match(line) {
                    let line = format!("{display}:{}:{}", index + 1, context::shorten(line, 1200));
                    bytes += line.len();
                    output.push(line);
                    if output.len() >= limit || bytes >= OUTPUT_LIMIT {
                        break;
                    }
                }
            }
        } else {
            let path = display.to_string();
            bytes += path.len();
            output.push(path);
        }
        if output.len() >= limit || bytes >= OUTPUT_LIMIT {
            break;
        }
    }
    if output.is_empty() {
        return Ok(Output::text("No matches"));
    }
    Ok(Output::text(output.join("\n")))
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
        assert!(!read_only(&exec_call(json!({"cmd": "ls"}))));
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

        // Valid subdirectory inside workspace succeeds.
        let out = run(
            &workspace,
            &commands,
            &exec_call(json!({"cmd": "pwd", "cwd": "sub"})),
            true,
            false,
        )
        .await
        .unwrap();
        assert!(!out.is_error);
    }
}

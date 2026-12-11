//! Optional file tools. Everything they do can be done with the shell tool;
//! they save the model quoting and escaping.

use std::path::Path;

use crate::{CancellationToken, Tool, ToolCall, ToolOutput, ToolSpec, async_trait};
use serde_json::json;

use super::bash::shorten;

fn spec(
    name: &str,
    description: &str,
    properties: serde_json::Value,
    required: &[&str],
) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": properties, "required": required}),
    }
}

/// The string argument `name`, or the error result that says it is missing.
fn text<'a>(call: &'a ToolCall, name: &str) -> Result<&'a str, ToolOutput> {
    let value = call.arguments[name].as_str();
    value.ok_or_else(|| {
        ToolOutput::error(format!("{} needs a string argument `{name}`.", call.name))
    })
}

/// Lines and bytes `read` returns at most in one call; it says where to go on.
const READ_LINES: usize = 2000;
const READ_BYTES: usize = 30_000;

pub struct Read;

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        let properties = json!({
            "path": {"type": "string"},
            "offset": {"type": "integer", "description": "First line to return, from 1."},
            "limit": {"type": "integer", "description": "How many lines to return."}
        });
        spec(
            "read",
            "Read a text file: up to 2000 lines or 30 KB from `offset`; the result says how to read on.",
            properties,
            &["path"],
        )
    }

    async fn execute(&self, call: &ToolCall, _: &CancellationToken) -> ToolOutput {
        let path = match text(call, "path") {
            Ok(path) => path,
            Err(output) => return output,
        };
        let content = match tokio::fs::read_to_string(path).await {
            Ok(content) => content,
            Err(error) => return ToolOutput::error(format!("Could not read {path}: {error}")),
        };
        let offset = call.arguments["offset"].as_u64().unwrap_or(1).max(1) as usize;
        let limit = call.arguments["limit"]
            .as_u64()
            .map_or(READ_LINES, |n| n as usize);
        let total = content.lines().count();
        let mut text = String::new();
        let mut last = offset - 1;
        for line in content.lines().skip(offset - 1).take(limit) {
            if !text.is_empty() && text.len() + line.len() > READ_BYTES {
                break;
            }
            text.push_str(line);
            text.push('\n');
            last += 1;
        }
        if last < total {
            text.push_str(&format!(
                "\n[lines {offset}-{last} of {total}; read on with offset={}]",
                last + 1
            ));
        }
        ToolOutput::ok(shorten(text))
    }
}

pub struct Write;

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        let properties = json!({"path": {"type": "string"}, "content": {"type": "string"}});
        let description =
            "Create or replace a file with this content. Missing folders are created.";
        spec("write", description, properties, &["path", "content"])
    }

    fn sequential(&self) -> bool {
        true
    }

    async fn execute(&self, call: &ToolCall, _: &CancellationToken) -> ToolOutput {
        let (path, content) = match (text(call, "path"), text(call, "content")) {
            (Ok(path), Ok(content)) => (path, content),
            (Err(output), _) | (_, Err(output)) => return output,
        };
        if let Some(folder) = Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            if let Err(error) = tokio::fs::create_dir_all(folder).await {
                return ToolOutput::error(format!(
                    "Could not create {}: {error}",
                    folder.display()
                ));
            }
        }
        match tokio::fs::write(path, content).await {
            Ok(()) => ToolOutput::ok(format!("Wrote {} bytes to {path}.", content.len())),
            Err(error) => ToolOutput::error(format!("Could not write {path}: {error}")),
        }
    }
}

pub struct Edit;

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        let properties = json!({
            "path": {"type": "string"},
            "old_string": {"type": "string", "description": "Exact text to replace. It must occur once, unless replace_all is set."},
            "new_string": {"type": "string"},
            "replace_all": {"type": "boolean"}
        });
        let description = "Replace exact text in a file.";
        spec(
            "edit",
            description,
            properties,
            &["path", "old_string", "new_string"],
        )
    }

    fn sequential(&self) -> bool {
        true
    }

    async fn execute(&self, call: &ToolCall, _: &CancellationToken) -> ToolOutput {
        let arguments = (
            text(call, "path"),
            text(call, "old_string"),
            text(call, "new_string"),
        );
        let (path, old, new) = match arguments {
            (Ok(path), Ok(old), Ok(new)) => (path, old, new),
            (Err(output), ..) | (_, Err(output), _) | (.., Err(output)) => return output,
        };
        let content = match tokio::fs::read_to_string(path).await {
            Ok(content) => content,
            Err(error) => return ToolOutput::error(format!("Could not read {path}: {error}")),
        };
        let found = if old.is_empty() {
            0
        } else {
            content.matches(old).count()
        };
        let all = call.arguments["replace_all"].as_bool().unwrap_or(false);
        if found == 0 {
            return ToolOutput::error(format!("`old_string` does not occur in {path}."));
        }
        if found > 1 && !all {
            let hint = "add surrounding text to make it unique, or set replace_all";
            return ToolOutput::error(format!(
                "`old_string` occurs {found} times in {path}; {hint}."
            ));
        }
        match tokio::fs::write(path, content.replace(old, new)).await {
            Ok(()) => ToolOutput::ok(format!("Replaced {found} occurrence(s) in {path}.")),
            Err(error) => ToolOutput::error(format!("Could not write {path}: {error}")),
        }
    }
}

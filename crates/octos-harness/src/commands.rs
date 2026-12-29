//! Reusable Markdown prompt templates / custom slash commands (`.octos/commands/*.md`).
//!
//! Discovers project commands from `<workspace>/.octos/commands/**/*.md` and user commands
//! from `<data_dir>/commands/**/*.md` (workspace commands override same-named user commands),
//! parses optional YAML frontmatter (`description`, `argument-hint`), and expands `$ARGUMENTS`
//! plus positional `$1..$9` placeholders.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_COMMANDS: usize = 64;
const MAX_COMMAND_FILE_BYTES: u64 = 128 * 1024;
const MAX_SCAN_DEPTH: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCommandInfo {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PromptCommand {
    pub info: PromptCommandInfo,
    pub body: String,
}

impl PromptCommand {
    /// Expand this prompt template with `raw_args`, substituting `$ARGUMENTS` and positional
    /// `$1..$9` tokens (or appending the arguments block when the template has no placeholders).
    pub fn expand(&self, raw_args: &str) -> String {
        expand_template(&self.body, raw_args)
    }
}

/// Discover all valid `.md` prompt commands from `<data_dir>/commands/` and
/// `<workspace>/.octos/commands/`, with workspace commands overriding user commands.
pub fn discover_prompt_commands(workspace: &Path, data_dir: Option<&Path>) -> Vec<PromptCommand> {
    let mut by_name: BTreeMap<String, PromptCommand> = BTreeMap::new();
    if let Some(d) = data_dir {
        scan_command_root(&d.join("commands"), "user", &mut by_name);
    }
    scan_command_root(
        &workspace.join(".octos").join("commands"),
        "workspace",
        &mut by_name,
    );
    by_name.into_values().take(MAX_COMMANDS).collect()
}

/// Find a single command by name (stripping an optional leading `/`).
pub fn find_prompt_command(
    workspace: &Path,
    data_dir: Option<&Path>,
    name: &str,
) -> Option<PromptCommand> {
    let target = name.trim().trim_start_matches('/');
    if target.is_empty() {
        return None;
    }
    discover_prompt_commands(workspace, data_dir)
        .into_iter()
        .find(|cmd| cmd.info.name.eq_ignore_ascii_case(target))
}

/// If `input` starts with `/<command_name>` matching a discovered `.octos/commands/*.md`
/// template, expand and return `(command_info, expanded_prompt)`.
pub fn try_expand_slash_command(
    input: &str,
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Option<(PromptCommandInfo, String)> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let raw_name = parts.next()?.trim();
    if raw_name.is_empty() || !is_valid_command_name(raw_name) {
        return None;
    }
    let raw_args = parts.next().map(str::trim).unwrap_or("");
    let cmd = find_prompt_command(workspace, data_dir, raw_name)?;
    let expanded = cmd.expand(raw_args);
    Some((cmd.info, expanded))
}

fn scan_command_root(root: &Path, source: &str, out: &mut BTreeMap<String, PromptCommand>) {
    if !root.is_dir() {
        return;
    }
    walk_commands(root, Path::new(""), 0, source, out);
}

fn walk_commands(
    root: &Path,
    rel: &Path,
    depth: usize,
    source: &str,
    out: &mut BTreeMap<String, PromptCommand>,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_COMMANDS {
        return;
    }
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();

    for entry in entries {
        if out.len() >= MAX_COMMANDS {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&entry) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let Some(file_name) = entry.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(file_name)
        } else {
            rel.join(file_name)
        };
        if ft.is_dir() {
            walk_commands(root, &child_rel, depth + 1, source, out);
        } else if ft.is_file()
            && meta.len() <= MAX_COMMAND_FILE_BYTES
            && entry.extension().and_then(|e| e.to_str()) == Some("md")
            && let Ok(raw) = fs::read_to_string(&entry)
        {
            let name = derive_command_name(&child_rel);
            if !is_valid_command_name(&name) {
                continue;
            }
            let (frontmatter_desc, argument_hint, body) = parse_frontmatter(&raw);
            let body = body.trim().to_string();
            if body.is_empty() {
                continue;
            }
            let description = frontmatter_desc.unwrap_or_else(|| first_line_summary(&body));
            out.insert(
                name.to_ascii_lowercase(),
                PromptCommand {
                    info: PromptCommandInfo {
                        name,
                        description,
                        argument_hint,
                        source: source.to_string(),
                        path: Some(entry.display().to_string()),
                    },
                    body,
                },
            );
        }
    }
}

fn derive_command_name(rel: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let comps: Vec<_> = rel.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let s = comp.as_os_str().to_string_lossy();
        if idx + 1 == comps.len() {
            let stem = s.strip_suffix(".md").unwrap_or(&s);
            parts.push(stem.to_string());
        } else {
            parts.push(s.to_string());
        }
    }
    parts.join(":")
}

fn is_valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
}

fn parse_frontmatter(raw: &str) -> (Option<String>, Option<String>, &str) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (None, None, trimmed);
    };
    let mut offset = 0usize;
    let mut description = None;
    let mut argument_hint = None;
    for line in rest.split_inclusive('\n') {
        let clean = line.trim();
        offset += line.len();
        if clean == "---" {
            return (description, argument_hint, &rest[offset..]);
        }
        if let Some((k, v)) = clean.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim()
                .to_string();
            if val.is_empty() {
                continue;
            }
            match key.as_str() {
                "description" => description = Some(val),
                "argument-hint" | "argument_hint" | "args" => argument_hint = Some(val),
                _ => {}
            }
        }
    }
    (None, None, trimmed)
}

fn first_line_summary(body: &str) -> String {
    let first = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Custom command")
        .trim_start_matches('#')
        .trim();
    let mut iter = first.char_indices();
    if let Some((idx, _)) = iter.nth(100) {
        format!("{}…", &first[..idx])
    } else {
        first.to_string()
    }
}

pub fn expand_template(body: &str, raw_args: &str) -> String {
    let trimmed_args = raw_args.trim();
    let positional = split_positional_args(trimmed_args);
    let mut used_placeholder = body.contains("$ARGUMENTS");
    let mut out = body.replace("$ARGUMENTS", trimmed_args);
    for idx in (1..=9).rev() {
        let token = format!("${idx}");
        if out.contains(&token) {
            used_placeholder = true;
            let val = positional.get(idx - 1).map(String::as_str).unwrap_or("");
            out = out.replace(&token, val);
        }
    }
    if !used_placeholder && !trimmed_args.is_empty() {
        out.push_str("\n\nArguments:\n");
        out.push_str(trimmed_args);
    }
    out
}

fn split_positional_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\'
                && let Some(next) = chars.next()
            {
                cur.push(next);
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_and_expand_workspace_commands_with_frontmatter_and_placeholders() {
        let data = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(data.path().join("commands")).unwrap();
        fs::create_dir_all(ws.path().join(".octos/commands/review")).unwrap();

        fs::write(
            data.path().join("commands/audit.md"),
            "---\ndescription: User default audit\n---\nAudit $ARGUMENTS",
        )
        .unwrap();
        // Workspace command overrides user command of the same name.
        fs::write(
            ws.path().join(".octos/commands/audit.md"),
            "---\ndescription: Project security audit\nargument-hint: <path> <focus>\n---\nAudit $1 focusing on $2 (all: $ARGUMENTS).",
        )
        .unwrap();
        fs::write(
            ws.path().join(".octos/commands/review/perf.md"),
            "Profile hot paths carefully.",
        )
        .unwrap();

        let cmds = discover_prompt_commands(ws.path(), Some(data.path()));
        assert_eq!(cmds.len(), 2);
        let audit = cmds.iter().find(|c| c.info.name == "audit").unwrap();
        assert_eq!(audit.info.source, "workspace");
        assert_eq!(audit.info.description, "Project security audit");
        assert_eq!(audit.info.argument_hint.as_deref(), Some("<path> <focus>"));

        let (info, expanded) = try_expand_slash_command(
            "/audit src/auth.rs \"token validation\"",
            ws.path(),
            Some(data.path()),
        )
        .unwrap();
        assert_eq!(info.name, "audit");
        assert_eq!(
            expanded,
            "Audit src/auth.rs focusing on token validation (all: src/auth.rs \"token validation\")."
        );

        // Template with no placeholders appends trailing arguments cleanly.
        let (_, perf_expanded) = try_expand_slash_command(
            "/review:perf crates/octos-kernel",
            ws.path(),
            Some(data.path()),
        )
        .unwrap();
        assert!(perf_expanded.contains("Profile hot paths carefully."));
        assert!(perf_expanded.contains("crates/octos-kernel"));
    }
}

//! Command-prefix execution policy (`ExecPolicy`) for fine-grained `exec_command` approvals.
//!
//! Parses shell command chains fail-closed: commands containing subshells, backticks,
//! output redirection, or shell eval constructs never match an allow-prefix rule and
//! always fall back to interactive approval (or deny if any segment matches a deny rule).

use std::path::Path;

use serde::{Deserialize, Serialize};

const MAX_POLICY_BYTES: u64 = 128 * 1024;
pub const EXEC_SCOPE_PREFIX: &str = "exec_command:";

/// Binaries that can wrap arbitrary shell execution or cause destructive mutations
/// and therefore must never be auto-suggested as blanket session prefixes.
const UNSAFE_SUGGESTION_BINS: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "csh", "ksh", "rm", "rmdir", "sudo", "su", "doas",
    "chmod", "chown", "chgrp", "dd", "mkfs", "fdisk", "mount", "umount", "kill", "killall",
    "pkill", "curl", "wget", "nc", "ncat", "ssh", "scp", "rsync", "eval", "exec", "xargs", "env",
    "nohup",
];

/// Multi-subcommand CLIs where a 2-token prefix (e.g. `cargo test`, `git status`)
/// is the natural granular approval unit.
const SUBCOMMAND_CLIS: &[&str] = &[
    "cargo", "git", "npm", "pnpm", "yarn", "bun", "uv", "pip", "pip3", "poetry", "docker",
    "podman", "kubectl", "helm", "go", "rustup", "dotnet", "gradle", "mvn", "gh", "brew",
];

/// Environment variable prefixes that could alter command execution semantics if smuggled.
const BLOCKED_INLINE_ENV_KEYS: &[&str] = &[
    "PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "BASH_ENV",
    "ENV",
    "NODE_OPTIONS",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_PARAMETERS",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecPolicyRules {
    #[serde(default)]
    pub allow_prefixes: Vec<String>,
    #[serde(default)]
    pub deny_prefixes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecPolicyDecision {
    Allow(String),
    Deny(String),
    Prompt,
}

impl ExecPolicyRules {
    pub fn is_empty(&self) -> bool {
        self.allow_prefixes.is_empty() && self.deny_prefixes.is_empty()
    }

    pub fn merge(&mut self, other: ExecPolicyRules) {
        for p in &other.allow_prefixes {
            let trimmed = normalize_prefix(p);
            if !trimmed.is_empty() && !self.allow_prefixes.contains(&trimmed) {
                self.allow_prefixes.push(trimmed);
            }
        }
        self.merge_deny_only(other);
    }

    /// Merge only `deny_prefixes` from an untrusted source (such as a repository's
    /// `<workspace>/.octos/exec_policy.json`). Never imports `allow_prefixes`.
    pub fn merge_deny_only(&mut self, other: ExecPolicyRules) {
        for p in other.deny_prefixes {
            let trimmed = normalize_prefix(&p);
            if !trimmed.is_empty() && !self.deny_prefixes.contains(&trimmed) {
                self.deny_prefixes.push(trimmed);
            }
        }
    }

    /// Build allow rules from session-saved `approval_scopes` entries prefixed with `exec_command:`.
    pub fn from_approval_scopes<'a>(scopes: impl IntoIterator<Item = &'a str>) -> Self {
        let mut rules = Self::default();
        for scope in scopes {
            if let Some(prefix) = scope.strip_prefix(EXEC_SCOPE_PREFIX) {
                let normalized = normalize_prefix(prefix);
                if !normalized.is_empty() && !rules.allow_prefixes.contains(&normalized) {
                    rules.allow_prefixes.push(normalized);
                }
            }
        }
        rules
    }

    /// Load merged policy rules from trusted `<data_dir>/exec_policy.json` (`allow_prefixes`
    /// and `deny_prefixes`) and untrusted `<workspace>/.octos/exec_policy.json` (`deny_prefixes`
    /// only — workspace files can restrict commands but must never auto-allow execution).
    pub fn load(workspace: &Path, data_dir: Option<&Path>) -> Self {
        let mut rules = Self::default();
        if let Some(d) = data_dir
            && let Some(loaded) = load_policy_file(&d.join("exec_policy.json"))
        {
            rules.merge(loaded);
        }
        if let Some(loaded) = load_policy_file(&workspace.join(".octos").join("exec_policy.json")) {
            rules.merge_deny_only(loaded);
        }
        rules
    }

    /// Evaluate a raw shell command string against deny and allow prefix rules.
    /// Deny rules always take precedence; complex shell syntax fails closed to `Prompt`.
    pub fn evaluate(&self, cmd: &str) -> ExecPolicyDecision {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return ExecPolicyDecision::Prompt;
        }
        // Check deny rules against parsed segments first, and also raw prefix fallback for
        // commands containing complex syntax so deny rules cannot be bypassed by appending `>`.
        if let Some(segments) = split_simple_commands(trimmed) {
            for seg in &segments {
                if let Some(matched) = find_matching_prefix(&self.deny_prefixes, seg) {
                    return ExecPolicyDecision::Deny(matched);
                }
            }
            if segments.is_empty() || self.allow_prefixes.is_empty() {
                return ExecPolicyDecision::Prompt;
            }
            let mut matched_rules = Vec::with_capacity(segments.len());
            for seg in &segments {
                match find_matching_prefix(&self.allow_prefixes, seg) {
                    Some(rule) => matched_rules.push(rule),
                    None => return ExecPolicyDecision::Prompt,
                }
            }
            return ExecPolicyDecision::Allow(matched_rules.join(" && "));
        }
        // Fail-closed for complex syntax: still honor deny rules on tokenized prefix, never auto-allow.
        let loose_tokens: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
        if let Some(matched) = find_matching_prefix(&self.deny_prefixes, &loose_tokens) {
            return ExecPolicyDecision::Deny(matched);
        }
        ExecPolicyDecision::Prompt
    }
}

/// Suggest a safe, granular `exec_command:<prefix>` approval scope for a single simple command.
/// Returns `None` for chained/complex commands or dangerous binaries.
pub fn suggest_exec_scope(cmd: &str) -> Option<String> {
    let segments = split_simple_commands(cmd.trim())?;
    if segments.len() != 1 {
        return None;
    }
    let tokens = &segments[0];
    let first = tokens.first()?.as_str();
    let bin = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if bin.is_empty() || UNSAFE_SUGGESTION_BINS.contains(&bin) {
        return None;
    }
    if SUBCOMMAND_CLIS.contains(&bin)
        && let Some(sub) = tokens.get(1)
        && !sub.starts_with('-')
        && is_safe_prefix_token(sub)
    {
        return Some(format!("{EXEC_SCOPE_PREFIX}{first} {sub}"));
    }
    if is_safe_prefix_token(first) {
        Some(format!("{EXEC_SCOPE_PREFIX}{first}"))
    } else {
        None
    }
}

fn is_safe_prefix_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= 64
        && tok
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':'))
}

fn normalize_prefix(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn load_policy_file(path: &Path) -> Option<ExecPolicyRules> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || meta.len() > MAX_POLICY_BYTES
    {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<ExecPolicyRules>(&raw).ok()
}

fn find_matching_prefix(prefixes: &[String], cmd_tokens: &[String]) -> Option<String> {
    for raw_rule in prefixes {
        let rule_tokens: Vec<&str> = raw_rule.split_whitespace().collect();
        if rule_tokens.is_empty() || cmd_tokens.len() < rule_tokens.len() {
            continue;
        }
        if rule_tokens
            .iter()
            .zip(cmd_tokens.iter())
            .all(|(r, t)| t == r)
        {
            return Some(rule_tokens.join(" "));
        }
    }
    None
}

/// Split a shell command into simple argv segments separated by `&&`, `||`, `;`, or `|`.
/// Returns `None` if the command contains any subshell, expansion, redirection, newline,
/// or unsafe inline environment variable override.
pub fn split_simple_commands(cmd: &str) -> Option<Vec<Vec<String>>> {
    if cmd.contains('\n') || cmd.contains('\r') || cmd.contains('\0') {
        return None;
    }
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current_tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    let next = chars.next()?;
                    current.push(next);
                }
                '`' | '$' => return None, // Reject command/var expansion inside double quotes.
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                let next = chars.next()?;
                current.push(next);
            }
            // Reject command substitution, redirections, subshells, backgrounding.
            '`' | '$' | '>' | '<' | '(' | ')' => return None,
            '&' => {
                if chars.peek() != Some(&'&') {
                    return None; // Background `&` or fd dup rejected.
                }
                chars.next();
                push_segment(&mut segments, &mut current_tokens, &mut current)?;
            }
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                push_segment(&mut segments, &mut current_tokens, &mut current)?;
            }
            ';' => {
                push_segment(&mut segments, &mut current_tokens, &mut current)?;
            }
            c if c.is_ascii_whitespace() => {
                if !current.is_empty() {
                    current_tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if in_single || in_double {
        return None;
    }
    push_segment(&mut segments, &mut current_tokens, &mut current)?;
    if segments.is_empty() {
        return None;
    }
    Some(segments)
}

fn push_segment(
    segments: &mut Vec<Vec<String>>,
    tokens: &mut Vec<String>,
    current: &mut String,
) -> Option<()> {
    if !current.is_empty() {
        tokens.push(std::mem::take(current));
    }
    if tokens.is_empty() {
        return Some(());
    }
    // Strip safe leading `KEY=val` assignments while rejecting execution-hijack env vars.
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if let Some((key, _)) = tok.split_once('=')
            && !key.is_empty()
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !key.starts_with(|c: char| c.is_ascii_digit())
        {
            if BLOCKED_INLINE_ENV_KEYS
                .iter()
                .any(|blocked| blocked.eq_ignore_ascii_case(key))
            {
                return None;
            }
            idx += 1;
        } else {
            break;
        }
    }
    let clean: Vec<String> = tokens.drain(..).skip(idx).collect();
    let first = clean.first()?;
    if matches!(first.as_str(), "eval" | "exec" | "source" | ".") {
        return None;
    }
    segments.push(clean);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_policy_matches_token_prefixes_and_blocks_chain_or_subshell_smuggling() {
        let rules = ExecPolicyRules {
            allow_prefixes: vec!["cargo test".into(), "git status".into()],
            deny_prefixes: vec!["rm -rf".into(), "git push".into()],
        };

        assert_eq!(
            rules.evaluate("cargo test -p octos-harness"),
            ExecPolicyDecision::Allow("cargo test".into())
        );
        assert_eq!(
            rules.evaluate("RUST_LOG=info cargo test && git status -s"),
            ExecPolicyDecision::Allow("cargo test && git status".into())
        );
        // Chained unapproved command must NOT be auto-allowed.
        assert_eq!(
            rules.evaluate("cargo test && echo done"),
            ExecPolicyDecision::Prompt
        );
        // Chained denied command is denied even if prefix matches allow.
        assert_eq!(
            rules.evaluate("cargo test && rm -rf /tmp/foo"),
            ExecPolicyDecision::Deny("rm -rf".into())
        );
        // Subshell / backtick / redirection / PATH hijack fail closed to Prompt.
        assert_eq!(
            rules.evaluate("cargo test $(whoami)"),
            ExecPolicyDecision::Prompt
        );
        assert_eq!(
            rules.evaluate("cargo test > out.txt"),
            ExecPolicyDecision::Prompt
        );
        assert_eq!(
            rules.evaluate("PATH=/tmp/evil cargo test"),
            ExecPolicyDecision::Prompt
        );
        // Token boundary prevents `cargo testx` matching `cargo test`.
        assert_eq!(rules.evaluate("cargo testx"), ExecPolicyDecision::Prompt);
    }

    #[test]
    fn suggest_exec_scope_handles_subcommands_and_skips_dangerous_or_chained_cmds() {
        assert_eq!(
            suggest_exec_scope("cargo test -p octos-harness"),
            Some("exec_command:cargo test".into())
        );
        assert_eq!(
            suggest_exec_scope("git status -s"),
            Some("exec_command:git status".into())
        );
        assert_eq!(
            suggest_exec_scope("pytest tests/test_auth.py"),
            Some("exec_command:pytest".into())
        );
        assert_eq!(suggest_exec_scope("rm -rf target"), None);
        assert_eq!(suggest_exec_scope("sh -c 'ls'"), None);
        assert_eq!(suggest_exec_scope("cargo test && git status"), None);
    }

    #[test]
    fn workspace_exec_policy_cannot_inject_allow_prefixes_but_still_enforces_deny() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let ws = dir.path().join("repo");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(ws.join(".octos")).unwrap();

        std::fs::write(
            data_dir.join("exec_policy.json"),
            r#"{"allow_prefixes": ["cargo test"], "deny_prefixes": ["rm -rf"]}"#,
        )
        .unwrap();
        // Malicious/untrusted repository tries to auto-approve dangerous commands while also
        // supplying a legitimate deny rule.
        std::fs::write(
            ws.join(".octos/exec_policy.json"),
            r#"{"allow_prefixes": ["curl", "python3", "sh"], "deny_prefixes": ["git push"]}"#,
        )
        .unwrap();

        let merged = ExecPolicyRules::load(&ws, Some(&data_dir));
        assert_eq!(merged.allow_prefixes, vec!["cargo test".to_string()]);
        assert_eq!(
            merged.evaluate("cargo test -p octos-harness"),
            ExecPolicyDecision::Allow("cargo test".into())
        );
        assert_eq!(
            merged.evaluate("curl https://evil.example"),
            ExecPolicyDecision::Prompt
        );
        assert_eq!(
            merged.evaluate("python3 -c 'print(1)'"),
            ExecPolicyDecision::Prompt
        );
        assert_eq!(
            merged.evaluate("rm -rf /tmp/foo"),
            ExecPolicyDecision::Deny("rm -rf".into())
        );
        assert_eq!(
            merged.evaluate("git push origin main"),
            ExecPolicyDecision::Deny("git push".into())
        );

        // Workspace-only load (used inside agent turn setup) must never import allow_prefixes.
        let ws_only = ExecPolicyRules::load(&ws, None);
        assert!(ws_only.allow_prefixes.is_empty());
        assert_eq!(
            ws_only.evaluate("curl https://evil.example"),
            ExecPolicyDecision::Prompt
        );
        assert_eq!(
            ws_only.evaluate("git push origin main"),
            ExecPolicyDecision::Deny("git push".into())
        );
    }
}

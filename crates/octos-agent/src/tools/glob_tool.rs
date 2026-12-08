//! Glob tool for finding files by pattern.

use std::path::PathBuf;

use async_trait::async_trait;
use eyre::{Result, WrapErr};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use octos_runtime_support::{PathClassification, SessionScope};
use serde::Deserialize;

use super::{Tool, ToolContext, ToolResult};
use crate::policy::FilesystemScope;

/// Tool for finding files matching a glob pattern.
pub struct GlobTool {
    /// Base directory for searches.
    base_dir: PathBuf,
    /// Effective filesystem scope.
    filesystem_scope: FilesystemScope,
}

impl GlobTool {
    /// Create a new glob tool.
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            filesystem_scope: FilesystemScope::Workspace,
        }
    }

    /// Set the effective filesystem scope.
    pub fn with_filesystem_scope(mut self, filesystem_scope: FilesystemScope) -> Self {
        self.filesystem_scope = filesystem_scope;
        self
    }
}

#[derive(Debug, Deserialize)]
// #1770: unknown keys are usually a typo of a real parameter; rejecting
// them (with a did-you-mean via `args::parse_tool_args`) lets the model
// self-correct instead of silently dropping its intent.
#[serde(deny_unknown_fields)]
struct GlobInput {
    /// Glob pattern to match (e.g., "**/*.rs", "src/*.py").
    pattern: String,
    /// Maximum number of results to return.
    #[serde(default = "default_limit")]
    limit: usize,
}

fn default_limit() -> usize {
    100
}

/// Directory NAMES whose subtrees are pruned during glob DESCENT.
///
/// mini5 soak motivation: a broad glob from an unscoped cwd (the home dir)
/// recursed into `~/Library/...`, emitting thousands of per-entry WARN lines
/// and running until the 1800s tool timeout fired. These trees are either
/// system/OS storage (`Library`) or build/VCS noise every search tool
/// (ripgrep, fd, the `ignore` crate) skips by default. Pruning them at
/// descent keeps a broad scan fast without flooding logs.
///
/// Conservative invariant: this is a DESCENT filter only — it never affects a
/// pattern that explicitly anchors AT one of these directories (the walker
/// root is never pruned), and it never touches files at any other depth.
const NOISY_SKIP_DIRS: &[&str] = &[
    "Library",      // macOS user Library (huge, system-managed)
    ".git",         // VCS internals
    "node_modules", // JS dependency tree
    "target",       // Rust build output
];

/// Whether a directory with this name should be pruned during glob descent.
fn is_noisy_skip_dir(name: &str) -> bool {
    NOISY_SKIP_DIRS.contains(&name)
}

/// Returns `true` if `dir_entry` is a directory that should be pruned from
/// traversal: either it is a well-known noisy/system dir (and not the walker
/// root itself), so we never descend into it. Used as a `WalkBuilder`
/// `filter_entry` predicate (the closure returns `false` to prune).
fn should_descend(dir_entry: &ignore::DirEntry, root: &std::path::Path) -> bool {
    // Never prune the walker root — anchoring a pattern AT a noisy dir must
    // still enumerate its contents.
    if dir_entry.path() == root {
        return true;
    }
    // Only directories are descent candidates; files always pass.
    let is_dir = dir_entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
    if !is_dir {
        return true;
    }
    let prune = dir_entry
        .file_name()
        .to_str()
        .map(is_noisy_skip_dir)
        .unwrap_or(false);
    !prune
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files matching a glob pattern. Use ** for recursive matching. Examples: '**/*.rs' finds all Rust files, 'src/**/*.py' finds Python files in src."
    }

    fn tags(&self) -> &[&str] {
        &["search", "code"]
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern to match (e.g., '**/*.rs', 'src/*.py')"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of results (default: 100)"
                }
            },
            "required": ["pattern"]
        })
    }

    async fn execute(&self, args: &serde_json::Value) -> Result<ToolResult> {
        // PR-B: legacy entry point routes through the typed path with a
        // zero-value context so out-of-band callers still get the same
        // SessionScope-aware behaviour when no scope is wired.
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolContext,
        args: &serde_json::Value,
    ) -> Result<ToolResult> {
        let input: GlobInput =
            super::args::parse_tool_args(self.name(), &self.input_schema(), args)?;

        let pattern = input.pattern.clone();
        let limit = input.limit;
        let filesystem_scope = self.filesystem_scope;

        // Reject `..` and absolute paths uniformly in scoped mode too.
        //
        // Round-2 codex follow-up: the scoped branch previously relaxed
        // `..` rejection on the theory that canonicalize+classify would
        // catch any escape at output time. That's true for the output,
        // but the underlying `glob::glob` walker can still TRAVERSE
        // out-of-scope directories during recursion (it follows
        // symlinks). The structural fix is to replace `glob::glob` with
        // a scoped `ignore::WalkBuilder` walker (see `run_glob_scoped`
        // below); the `..` rejection here is now defense-in-depth and
        // gives the LLM a clear error message rather than silently
        // returning zero matches.
        if !filesystem_scope.is_host() && pattern.contains("..") {
            return Ok(ToolResult::fail(
                "Absolute paths and '..' are not allowed in glob patterns",
            ));
        }
        if ctx.session_scope.is_none() && !filesystem_scope.is_host() && pattern.starts_with('/') {
            return Ok(ToolResult::fail(
                "Absolute paths and '..' are not allowed in glob patterns",
            ));
        }

        // Interim mitigation (#1378, superseded by #1377): redirect upload-handle
        // / `up/` namespace patterns to read_file BEFORE globbing, so a decoded
        // handle is never returned as a workspace match (consistent with
        // read_file/list_dir which treat decoded `up/...` as uploads). A
        // non-handle `up/...` beside a real `up/` dir returns None and globs
        // normally; one with no real `up/` dir is redirected here rather than
        // surfacing the misleading empty "No files found".
        let ws_root = ctx
            .session_scope
            .as_ref()
            .map(|s| s.workspace().to_path_buf())
            .unwrap_or_else(|| self.base_dir.clone());
        if let Some(guidance) = super::upload_namespace_redirect(&pattern, &ws_root) {
            return Ok(ToolResult::fail(guidance.to_string()));
        }

        let scope = ctx.session_scope.clone();
        let base_dir = self.base_dir.clone();
        let pattern_clone = pattern.clone();

        // Run glob in blocking task. Scoped vs legacy branches diverge
        // entirely so each implementation is self-contained.
        let result = tokio::task::spawn_blocking(move || match scope {
            Some(scope) => run_glob_scoped(&scope, pattern_clone, limit),
            None => run_glob_legacy(base_dir, filesystem_scope, pattern_clone, limit),
        })
        .await??;

        if result.is_empty() {
            Ok(ToolResult::ok(format!(
                "No files found matching pattern: {}",
                input.pattern
            )))
        } else {
            let count = result.len();
            let output = format!("Found {} file(s):\n{}", count, result.join("\n"));
            Ok(ToolResult::ok(output))
        }
    }
}

/// Compile one glob (`*` does not cross `/`) into a matcher set.
fn build_glob_set(glob_pattern: &str) -> Result<GlobSet> {
    let glob = GlobBuilder::new(glob_pattern)
        .literal_separator(true)
        .build()
        .wrap_err_with(|| format!("invalid glob pattern: {glob_pattern}"))?;
    let mut builder = GlobSetBuilder::new();
    builder.add(glob);
    builder.build().wrap_err("globset build failed")
}

/// Walk `root` without following symlinks, pruning noisy/system trees during
/// descent (FIX 2); the root itself is never pruned.
fn pruned_walker(root: &std::path::Path) -> ignore::Walk {
    let walk_root = root.to_path_buf();
    WalkBuilder::new(root)
        .follow_links(false)
        .hidden(false)
        .git_ignore(false)
        .filter_entry(move |e| should_descend(e, &walk_root))
        .build()
}

/// Split a glob pattern into the longest non-glob prefix and the
/// remaining pattern. The prefix is the leading portion that contains
/// no glob metacharacters (`*`, `?`, `[`); we walk back to the last `/`
/// before the first metachar so the prefix names a real directory we
/// can root a `WalkBuilder` at.
///
/// Returns `(prefix, remainder)` where `prefix` may be empty (no `/`
/// before the first metachar) and `remainder` is the rest of the
/// pattern after the prefix (which may itself contain literal path
/// components followed by metacharacters).
///
/// Examples:
/// - `"**/*.rs"`                   -> (`""`, `"**/*.rs"`)
/// - `"src/**/*.rs"`               -> (`"src"`, `"**/*.rs"`)
/// - `"src/lib.rs"`                -> (`"src/lib.rs"`, `""`)
/// - `"/abs/path/styles/*.toml"`   -> (`"/abs/path/styles"`, `"*.toml"`)
fn split_glob_prefix(pattern: &str) -> (String, String) {
    let bytes = pattern.as_bytes();
    let mut first_meta: Option<usize> = None;
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'*' | b'?' | b'[') {
            first_meta = Some(i);
            break;
        }
    }
    match first_meta {
        None => (pattern.to_string(), String::new()),
        Some(idx) => {
            // Walk back to the last `/` before idx; the prefix ends at
            // that separator (exclusive of the leading content up to
            // and including the slash).
            let prefix_end = pattern[..idx].rfind('/').map(|p| p + 1).unwrap_or(0);
            let prefix = pattern[..prefix_end].trim_end_matches('/').to_string();
            let remainder = pattern[prefix_end..].to_string();
            (prefix, remainder)
        }
    }
}

/// Scoped walker for `SessionScope`-aware glob execution.
///
/// Design (codex round-2 BLOCKER fix):
/// 1. Compute the longest non-glob prefix of the pattern.
/// 2. Anchor the walker root: relative patterns root at
///    `scope.workspace().join(prefix)`; absolute patterns use the
///    prefix verbatim (with `/` as a degenerate root that classifies
///    `OutOfScope`).
/// 3. Canonicalize + classify the walker root. If it lands
///    `OutOfScope`, refuse before walking.
/// 4. Build a `globset::GlobSet` from the **remaining** pattern. The
///    walker enumerates real on-disk entries; we match the entry's
///    path-relative-to-root against the globset.
/// 5. Walk via `ignore::WalkBuilder::follow_links(false)` so symlinks
///    are NOT traversed during descent. The walker still surfaces the
///    symlink ENTRY itself; canonicalize+classify drops it if the
///    target escapes scope.
fn run_glob_walk(
    anchor_dir: &std::path::Path,
    allow_absolute: bool,
    scope: Option<&SessionScope>,
    pattern: String,
    limit: usize,
) -> Result<Vec<String>> {
    let pattern_path = PathBuf::from(&pattern);
    let (prefix, remainder) = split_glob_prefix(&pattern);
    let root = if allow_absolute && pattern_path.is_absolute() {
        if prefix.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(&prefix)
        }
    } else if prefix.is_empty() {
        anchor_dir.to_path_buf()
    } else {
        anchor_dir.join(&prefix)
    };

    let in_scope = |p: &std::path::Path| {
        scope
            .is_none_or(|s| !matches!(s.classify_canonical_path(p), PathClassification::OutOfScope))
    };
    if !in_scope(&root) {
        return Ok(Vec::new());
    }

    let display_rel = |p: &std::path::Path| {
        p.strip_prefix(anchor_dir)
            .unwrap_or(p)
            .display()
            .to_string()
    };

    let mut files = Vec::new();
    if remainder.is_empty() {
        if root.is_file() && in_scope(&root) {
            files.push(display_rel(&root));
        }
        return Ok(files);
    }

    let glob_set = build_glob_set(&remainder)?;
    for entry in pruned_walker(&root) {
        if files.len() >= limit {
            tracing::info!(limit, "glob result truncated at limit");
            break;
        }
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(error = %e, "glob walker entry skipped (unreadable)");
                continue;
            }
        };
        let path = entry.path();
        if path == root || path.is_dir() || !in_scope(path) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&root) else {
            continue;
        };
        if glob_set.is_match(rel) {
            files.push(display_rel(path));
        }
    }
    Ok(files)
}

fn run_glob_scoped(scope: &SessionScope, pattern: String, limit: usize) -> Result<Vec<String>> {
    run_glob_walk(scope.workspace(), true, Some(scope), pattern, limit)
}

fn run_glob_legacy(
    base_dir: PathBuf,
    filesystem_scope: FilesystemScope,
    pattern: String,
    limit: usize,
) -> Result<Vec<String>> {
    run_glob_walk(&base_dir, filesystem_scope.is_host(), None, pattern, limit)
}

//! Read-only workspace Git status and uncommitted diff (`UPCR-2026-R567F4F83`).

use super::super::*;
use octos_ui_protocol::ui_protocol::{
    DiffPreview, DiffPreviewFile, DiffPreviewFileStatus, DiffPreviewHunk, DiffPreviewLine,
    DiffPreviewLineKind, PreviewId, UiProtocolCapabilities, WorkMode,
};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use uuid::Uuid;

pub(in super::super) const FEATURE: &str = "diff.workspace.v1";
pub(in super::super) const METHOD: &str = "diff/workspace/get";

const MAX_FILES: usize = 200;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const MAX_UNTRACKED_FILE_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
struct Params {
    session_id: SessionKey,
    #[serde(default)]
    session_ref: Option<String>,
    #[serde(default)]
    #[serde(rename = "profile_id")]
    _profile_id: Option<String>,
}

fn unavailable(kind: &str, message: &str) -> RpcError {
    RpcError::new(-32004, message).with_data(json!({ "kind": kind }))
}

fn forbidden(kind: &str, message: &str) -> RpcError {
    RpcError::new(-32003, message).with_data(json!({ "kind": kind }))
}

fn session_workspace_root(
    ws: &WsConnection,
    state: &AppState,
    opened: &OpenedStore,
    work_mode: Option<WorkMode>,
) -> Option<PathBuf> {
    if ws.is_external() || ws.session_ingress || !ws.server_owns_turns() {
        return None;
    }
    if work_mode == Some(WorkMode::Chat) {
        return None;
    }
    let raw_root = &opened.workspace.as_ref()?.root;
    let root = dunce::canonicalize(raw_root).ok()?;
    if !root.is_dir() || path_overlaps_chat_folders(state, &root) {
        return None;
    }
    Some(root)
}

pub(in super::super) fn advertise(
    ws: &WsConnection,
    state: &AppState,
    opened: &OpenedStore,
    work_mode: Option<WorkMode>,
    caps: &mut UiProtocolCapabilities,
) {
    if session_workspace_root(ws, state, opened, work_mode).is_none() {
        return;
    }
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.to_owned());
    }
    if !caps.supported_methods.iter().any(|m| m == METHOD) {
        caps.supported_methods.push(METHOD.to_owned());
    }
}

pub(in super::super) async fn dispatch(
    ws: &WsConnection,
    state: &Arc<AppState>,
    connection_profile_id: Option<&str>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if ws.is_external() || ws.session_ingress || !ws.server_owns_turns() {
        return Err(forbidden(
            "permission_denied",
            "Workspace Git diff is unavailable on this connection",
        ));
    }
    let params: Params = serde_json::from_value(request.params.clone())
        .map_err(|_| RpcError::invalid_params("Invalid diff/workspace/get parameters"))?;
    let opened = ws
        .resolve_open_store(
            state,
            connection_profile_id,
            &params.session_id,
            params.session_ref.as_deref(),
        )?
        .ok_or_else(|| {
            forbidden(
                "workspace_unavailable",
                "Session must be opened in a workspace before reading Git diff",
            )
        })?;
    let root = session_workspace_root(ws, state, &opened, None).ok_or_else(|| {
        forbidden(
            "workspace_unavailable",
            "Workspace Git diff is unavailable for this session",
        )
    })?;
    let root = session_worktree::effective_git_root(state, &opened.profile, &root, &opened.wire_id);
    let session_id = params.session_id;
    tokio::task::spawn_blocking(move || read_workspace_git_diff(session_id, &root))
        .await
        .map_err(|err| RpcError::internal_error(format!("workspace Git diff task failed: {err}")))?
}

fn git_cmd(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

fn run_git(root: &Path, args: &[&str]) -> Result<std::process::Output, RpcError> {
    git_cmd(root).args(args).output().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            unavailable("git_unavailable", "Git is not available on this server")
        } else {
            RpcError::internal_error(format!("failed to invoke git: {err}"))
        }
    })
}

fn is_safe_relative(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    let mut has_normal = false;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn strip_repo_prefix(path: &str, prefix: &str) -> Option<String> {
    let stripped = if prefix.is_empty() {
        path
    } else {
        path.strip_prefix(prefix)?
    };
    let normalized = stripped.replace('\\', "/");
    is_safe_relative(&normalized).then_some(normalized)
}

fn parse_porcelain_z(bytes: &[u8], prefix: &str) -> (usize, usize, usize, Vec<String>) {
    let mut staged = 0usize;
    let mut unstaged = 0usize;
    let mut untracked = 0usize;
    let mut untracked_paths = Vec::new();
    let mut parts = bytes.split(|b| *b == 0);
    while let Some(entry) = parts.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let path_str = String::from_utf8_lossy(&entry[3..]);
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let _ = parts.next();
        }
        let Some(rel) = strip_repo_prefix(&path_str, prefix) else {
            continue;
        };
        if x == '?' && y == '?' {
            untracked += 1;
            untracked_paths.push(rel);
        } else {
            if x != ' ' && x != '!' {
                staged += 1;
            }
            if y != ' ' && y != '!' {
                unstaged += 1;
            }
        }
    }
    untracked_paths.sort();
    (staged, unstaged, untracked, untracked_paths)
}

fn truncate_diff_at_file_boundary(raw: &str, budget: usize) -> (&str, bool) {
    if raw.len() <= budget {
        return (raw, false);
    }
    let mut end = budget;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &raw[..end];
    if let Some(idx) = prefix.rfind("\ndiff --git ") {
        (&raw[..idx], true)
    } else {
        ("", true)
    }
}

fn build_untracked_file(
    root: &Path,
    rel: &str,
    remaining_budget: &mut usize,
    truncated: &mut bool,
) -> DiffPreviewFile {
    let full = root.join(rel);
    let mut file = DiffPreviewFile {
        path: rel.to_owned(),
        old_path: None,
        status: DiffPreviewFileStatus::Added,
        hunks: Vec::new(),
    };
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return file;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return file;
    }
    let Ok(parent) = full.parent().map(dunce::canonicalize).transpose() else {
        return file;
    };
    if !parent.is_some_and(|p| p.starts_with(root)) {
        return file;
    }
    let size = meta.len() as usize;
    if size > MAX_UNTRACKED_FILE_BYTES || size > *remaining_budget {
        *truncated = true;
        return file;
    }
    let Ok(bytes) = std::fs::read(&full) else {
        return file;
    };
    if bytes.len() > MAX_UNTRACKED_FILE_BYTES || bytes.len() > *remaining_budget {
        *truncated = true;
        return file;
    }
    if bytes.contains(&0) {
        return file;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return file;
    };
    *remaining_budget = remaining_budget.saturating_sub(bytes.len());
    let lines: Vec<DiffPreviewLine> = text
        .lines()
        .enumerate()
        .map(|(idx, line)| DiffPreviewLine {
            kind: DiffPreviewLineKind::Added,
            content: line.to_owned(),
            old_line: None,
            new_line: Some((idx + 1) as u32),
        })
        .collect();
    if !lines.is_empty() {
        let header = format!("@@ -0,0 +1,{} @@", lines.len());
        file.hunks.push(DiffPreviewHunk { header, lines });
    }
    file
}

fn read_workspace_git_diff(session_id: SessionKey, root: &Path) -> Result<Value, RpcError> {
    let probe = run_git(root, &["rev-parse", "--is-inside-work-tree"])?;
    if !probe.status.success() || String::from_utf8_lossy(&probe.stdout).trim() != "true" {
        return Err(unavailable(
            "not_git_repository",
            "Workspace is not a Git repository",
        ));
    }

    let branch_out = run_git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let branch = if branch_out.status.success() {
        let name = String::from_utf8_lossy(&branch_out.stdout)
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    } else {
        None
    };
    let head_out = run_git(root, &["rev-parse", "--quiet", "--verify", "HEAD"])?;
    let has_head = head_out.status.success();
    let detached = has_head && branch.is_none();

    let prefix_out = run_git(root, &["rev-parse", "--show-prefix"])?;
    let prefix = if prefix_out.status.success() {
        String::from_utf8_lossy(&prefix_out.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_owned()
    } else {
        String::new()
    };

    let status_out = run_git(
        root,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--",
            ".",
        ],
    )?;
    if !status_out.status.success() {
        return Err(RpcError::internal_error(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status_out.stderr).trim()
        )));
    }
    let (staged_count, unstaged_count, untracked_count, untracked_paths) =
        parse_porcelain_z(&status_out.stdout, &prefix);

    let diff_args: &[&str] = if has_head {
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--relative",
            "--no-ext-diff",
            "--no-color",
            "-M",
            "HEAD",
            "--",
            ".",
        ]
    } else {
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--relative",
            "--no-ext-diff",
            "--no-color",
            "-M",
            "--cached",
            "--",
            ".",
        ]
    };
    let diff_out = run_git(root, diff_args)?;
    if !diff_out.status.success() {
        return Err(RpcError::internal_error(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&diff_out.stderr).trim()
        )));
    }

    let raw_diff = String::from_utf8_lossy(&diff_out.stdout);
    let (bounded_diff, mut truncated) = truncate_diff_at_file_boundary(&raw_diff, MAX_DIFF_BYTES);
    let mut remaining_budget = MAX_DIFF_BYTES.saturating_sub(bounded_diff.len());

    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    if let Some(parsed) = crate::ui_stores::diff::parse_unified_diff_preview_files(bounded_diff) {
        for mut file in parsed {
            if !is_safe_relative(&file.path) {
                continue;
            }
            if files.len() >= MAX_FILES {
                truncated = true;
                break;
            }
            if file.status != DiffPreviewFileStatus::Renamed
                && file.old_path.as_deref() == Some(file.path.as_str())
            {
                file.old_path = None;
            }
            seen_paths.insert(file.path.clone());
            files.push(file);
        }
    }

    for rel in untracked_paths {
        if seen_paths.contains(&rel) {
            continue;
        }
        if files.len() >= MAX_FILES {
            truncated = true;
            break;
        }
        seen_paths.insert(rel.clone());
        files.push(build_untracked_file(
            root,
            &rel,
            &mut remaining_budget,
            &mut truncated,
        ));
    }

    let title = match (&branch, detached) {
        (Some(name), _) => format!("Uncommitted changes ({name})"),
        (None, true) => "Uncommitted changes (detached HEAD)".to_owned(),
        (None, false) => "Uncommitted changes".to_owned(),
    };

    let preview = DiffPreview {
        session_id,
        preview_id: PreviewId(Uuid::now_v7()),
        title: Some(title),
        files,
    };

    Ok(json!({
        "status": "ok",
        "source": "workspace_git",
        "preview": preview,
        "git": {
            "branch": branch,
            "detached": detached,
            "staged_count": staged_count,
            "unstaged_count": unstaged_count,
            "untracked_count": untracked_count,
            "truncated": truncated,
        }
    }))
}

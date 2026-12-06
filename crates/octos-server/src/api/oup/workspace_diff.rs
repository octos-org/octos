//! Read-only workspace Git status and uncommitted diff (`UPCR-2026-R567F4F83`).

use super::super::*;
use octos_ui_protocol::ui_protocol::{
    DiffPreview, DiffPreviewFile, DiffPreviewFileStatus, DiffPreviewHunk, DiffPreviewLine,
    DiffPreviewLineKind, PreviewId, UiProtocolCapabilities, WorkMode,
};
use std::collections::HashSet;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    Arc as StdArc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(in super::super) const FEATURE: &str = "diff.workspace.v1";
pub(in super::super) const METHOD: &str = "diff/workspace/get";

const MAX_FILES: usize = 200;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const MAX_STATUS_BYTES: usize = 256 * 1024;
const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_META_BYTES: usize = 16 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_UNTRACKED_FILE_BYTES: usize = 64 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";

/// Fixed command-scope Git overrides that disable hooks, fsmonitor, pagers,
/// external diff/attributes, background maintenance, and lazy network fetches.
const FIXED_OVERRIDES: &[(&str, &str)] = &[
    ("core.hooksPath", NULL_DEVICE),
    ("core.fsmonitor", "false"),
    ("core.attributesFile", NULL_DEVICE),
    ("core.untrackedCache", "false"),
    ("core.quotepath", "false"),
    ("core.pager", "cat"),
    ("core.editor", ":"),
    ("sequence.editor", ":"),
    ("core.sshCommand", ""),
    ("core.askPass", ""),
    ("core.gitProxy", ""),
    ("core.alternateRefsCommand", ""),
    ("commit.gpgSign", "false"),
    ("tag.gpgSign", "false"),
    ("log.showSignature", "false"),
    ("gc.auto", "0"),
    ("maintenance.auto", "false"),
    ("status.submoduleSummary", "false"),
    ("diff.external", ""),
    ("diff.noprefix", "false"),
    ("diff.mnemonicPrefix", "false"),
    ("pager.status", "false"),
    ("pager.diff", "false"),
    ("pager.rev-parse", "false"),
    ("pager.config", "false"),
    ("protocol.ext.allow", "never"),
];

#[derive(Debug, Deserialize)]
struct Params {
    session_id: SessionKey,
    #[serde(default)]
    session_ref: Option<String>,
    #[serde(default)]
    #[serde(rename = "profile_id")]
    _profile_id: Option<String>,
}

struct BoundedGitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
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

fn base_git_cmd(root: &Path, overrides: &[(String, String)]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("--no-pager")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dunce::simplified(root))
        .stdin(Stdio::null());
    octos_runtime_support::sanitize_git_command_env(&mut cmd);
    for key in [
        "GIT_CONFIG_PARAMETERS",
        "GIT_EXTERNAL_DIFF",
        "GIT_SSH_COMMAND",
        "GIT_SSH",
        "GIT_ASKPASS",
        "SSH_ASKPASS",
        "GIT_EDITOR",
        "GIT_SEQUENCE_EDITOR",
    ] {
        cmd.env_remove(key);
    }
    for (name, _) in std::env::vars_os() {
        if let Some(s) = name.to_str()
            && (s.eq_ignore_ascii_case("GIT_CONFIG_COUNT")
                || s.to_ascii_uppercase().starts_with("GIT_CONFIG_KEY_")
                || s.to_ascii_uppercase().starts_with("GIT_CONFIG_VALUE_"))
        {
            cmd.env_remove(&name);
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_CONFIG_COUNT", overrides.len().to_string());
    for (idx, (k, v)) in overrides.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{idx}"), k)
            .env(format!("GIT_CONFIG_VALUE_{idx}"), v);
    }
    cmd
}

fn read_capped_stream<R: Read>(
    mut reader: R,
    limit: usize,
    hit_cap: Option<StdArc<AtomicBool>>,
    drain_after_cap: bool,
) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if !truncated {
                    let room = limit.saturating_sub(out.len());
                    if n <= room {
                        out.extend_from_slice(&chunk[..n]);
                    } else {
                        out.extend_from_slice(&chunk[..room]);
                        truncated = true;
                        if let Some(flag) = &hit_cap {
                            flag.store(true, Ordering::Release);
                        }
                        if !drain_after_cap {
                            break;
                        }
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

fn run_git_bounded(
    root: &Path,
    overrides: &[(String, String)],
    args: &[&str],
    max_stdout: usize,
) -> Result<BoundedGitOutput, RpcError> {
    let mut cmd = base_git_cmd(root, overrides);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            unavailable("git_unavailable", "Git is not available on this server")
        } else {
            RpcError::internal_error(format!("failed to invoke git: {err}"))
        }
    })?;

    let hit_cap = StdArc::new(AtomicBool::new(false));
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let cap_flag = StdArc::clone(&hit_cap);
    let stdout_handle = std::thread::spawn(move || match stdout_pipe {
        Some(pipe) => read_capped_stream(pipe, max_stdout, Some(cap_flag), false),
        None => (Vec::new(), false),
    });
    let stderr_handle = std::thread::spawn(move || match stderr_pipe {
        Some(pipe) => read_capped_stream(pipe, MAX_STDERR_BYTES, None, true).0,
        None => Vec::new(),
    });

    let deadline = Instant::now() + GIT_TIMEOUT;
    let mut killed_for_cap = false;
    let status = loop {
        if hit_cap.load(Ordering::Acquire) {
            killed_for_cap = true;
            let _ = child.kill();
            break child.wait().map_err(|err| {
                RpcError::internal_error(format!("failed waiting on capped git process: {err}"))
            })?;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(RpcError::internal_error(format!(
                        "git timed out after {}s",
                        GIT_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(RpcError::internal_error(format!(
                    "failed waiting on git process: {err}"
                )));
            }
        }
    };

    let (stdout, pipe_truncated) = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(BoundedGitOutput {
        status,
        stdout,
        stderr,
        stdout_truncated: killed_for_cap || pipe_truncated,
    })
}

fn fixed_overrides() -> Vec<(String, String)> {
    FIXED_OVERRIDES
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn classify_program_key(key: &str) -> Option<(Option<&'static str>, Option<String>)> {
    let (section_raw, rest) = key.split_once('.')?;
    let section = section_raw.to_ascii_lowercase();
    let (subsection, var_raw) = match rest.rsplit_once('.') {
        Some((sub, var)) => (Some(sub), var),
        None => (None, rest),
    };
    let var = var_raw.to_ascii_lowercase();
    match section.as_str() {
        "filter" => {
            let sub = subsection?;
            match var.as_str() {
                "clean" | "smudge" | "process" => {
                    Some((Some(""), Some(format!("filter.{sub}.required"))))
                }
                "required" => Some((Some("false"), None)),
                _ => None,
            }
        }
        "diff" => match var.as_str() {
            "external" => Some((Some(""), None)),
            "command" | "textconv" if subsection.is_some() => Some((Some(""), None)),
            "cachetextconv" if subsection.is_some() => Some((Some("false"), None)),
            _ => None,
        },
        "merge" if subsection.is_some() && var == "driver" => Some((Some(""), None)),
        "gpg" if var == "program" => Some((Some(""), None)),
        "credential" if var == "helper" => Some((Some(""), None)),
        "pager" => Some((Some("false"), None)),
        "core" => match var.as_str() {
            "fsmonitor" => Some((Some("false"), None)),
            "hookspath" | "attributesfile" => Some((Some(NULL_DEVICE), None)),
            "sshcommand" | "gitproxy" | "askpass" | "alternaterefscommand" => {
                Some((Some(""), None))
            }
            "editor" => Some((Some(":"), None)),
            "pager" => Some((Some("cat"), None)),
            _ => None,
        },
        "sequence" if var == "editor" => Some((Some(":"), None)),
        "uploadpack" if var == "packobjectshook" => Some((Some(""), None)),
        "remote" if matches!(var.as_str(), "uploadpack" | "receivepack") => Some((Some(""), None)),
        "submodule" if var == "update" => Some((Some(""), None)),
        _ => None,
    }
}

/// Enumerate every effective Git config key across all scopes (including
/// `include` / `includeIf`, local, worktree, global, and system) and build
/// command-scope overrides neutralizing every program-launching setting.
/// Fails closed if config enumeration fails, times out, truncates, or contains
/// non-UTF-8 keys that could evade subsection matching.
fn collect_readonly_overrides(root: &Path) -> Result<Vec<(String, String)>, RpcError> {
    let mut overrides = fixed_overrides();
    let cfg_out = run_git_bounded(
        root,
        &overrides,
        &["config", "--list", "--includes", "-z"],
        MAX_CONFIG_BYTES,
    )?;
    if cfg_out.stdout_truncated {
        return Err(RpcError::internal_error(
            "git config output exceeded safety limit",
        ));
    }
    if !cfg_out.status.success() {
        return Err(RpcError::internal_error(format!(
            "git config inspection failed: {}",
            String::from_utf8_lossy(&cfg_out.stderr).trim()
        )));
    }
    let mut seen: HashSet<String> = overrides.iter().map(|(k, _)| k.clone()).collect();
    for record in cfg_out.stdout.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        let key_bytes = record.split(|b| *b == b'\n').next().unwrap_or(record);
        let key = std::str::from_utf8(key_bytes).map_err(|_| {
            RpcError::internal_error("git config contains non-UTF-8 key; refusing read-only diff")
        })?;
        if let Some((val_opt, extra_required)) = classify_program_key(key) {
            if let Some(val) = val_opt
                && seen.insert(key.to_owned())
            {
                overrides.push((key.to_owned(), val.to_owned()));
            }
            if let Some(req_key) = extra_required
                && seen.insert(req_key.clone())
            {
                overrides.push((req_key, "false".to_owned()));
            }
        }
    }
    Ok(overrides)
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

fn parse_porcelain_z(
    bytes: &[u8],
    prefix: &str,
    stream_truncated: bool,
) -> (usize, usize, usize, Vec<String>, bool) {
    // If the stdout stream was cut mid-record at MAX_STATUS_BYTES, ignore any
    // trailing incomplete entry after the last NUL byte.
    let complete = if stream_truncated {
        match bytes.iter().rposition(|b| *b == 0) {
            Some(pos) => &bytes[..=pos],
            None => &[],
        }
    } else {
        bytes
    };
    let mut staged = 0usize;
    let mut unstaged = 0usize;
    let mut untracked = 0usize;
    let mut untracked_paths = Vec::new();
    let mut truncated = stream_truncated;
    let mut parts = complete.split(|b| *b == 0);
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
            if untracked_paths.len() < MAX_FILES {
                untracked_paths.push(rel);
            } else {
                truncated = true;
            }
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
    (staged, unstaged, untracked, untracked_paths, truncated)
}

fn truncate_diff_at_file_boundary(
    raw: &str,
    budget: usize,
    already_truncated: bool,
) -> (&str, bool) {
    if !already_truncated && raw.len() <= budget {
        return (raw, false);
    }
    let mut end = raw.len().min(budget);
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

/// Open an untracked file beneath `root_dir` component-by-component without
/// following any symlinks at any ancestor or leaf (`open_dir_nofollow` +
/// `O_NOFOLLOW | O_NONBLOCK` on Unix, `FollowSymlinks::No` on non-Unix).
fn open_untracked_nofollow(root_dir: &std::fs::File, rel: &str) -> Option<std::fs::File> {
    let comps: Vec<&std::ffi::OsStr> = Path::new(rel)
        .components()
        .map(|c| match c {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let (leaf, parents) = comps.split_last()?;
    let mut current: Option<std::fs::File> = None;
    for part in parents {
        let base = current.as_ref().unwrap_or(root_dir);
        let next = cap_primitives::fs::open_dir_nofollow(base, Path::new(part)).ok()?;
        current = Some(next);
    }
    let parent_fd = current.as_ref().unwrap_or(root_dir);
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, openat};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        openat(parent_fd, *leaf, flags, Mode::empty())
            .ok()
            .map(std::fs::File::from)
    }
    #[cfg(not(unix))]
    {
        let mut opts = cap_primitives::fs::OpenOptions::new();
        opts.read(true)
            ._cap_fs_ext_follow(cap_primitives::fs::FollowSymlinks::No);
        cap_primitives::fs::open(parent_fd, Path::new(leaf), &opts).ok()
    }
}

fn build_untracked_file(
    root_dir: Option<&std::fs::File>,
    rel: &str,
    remaining_budget: &mut usize,
    truncated: &mut bool,
) -> DiffPreviewFile {
    let mut file = DiffPreviewFile {
        path: rel.to_owned(),
        old_path: None,
        status: DiffPreviewFileStatus::Added,
        hunks: Vec::new(),
    };
    let Some(root_dir) = root_dir else {
        return file;
    };
    let Some(handle) = open_untracked_nofollow(root_dir, rel) else {
        return file;
    };
    let Ok(meta) = handle.metadata() else {
        return file;
    };
    if !meta.is_file() {
        return file;
    }
    let limit = MAX_UNTRACKED_FILE_BYTES.min(*remaining_budget);
    if meta.len() > limit as u64 {
        *truncated = true;
        return file;
    }
    let mut bytes = Vec::new();
    if handle
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return file;
    }
    if bytes.len() > limit {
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
    let base_overrides = fixed_overrides();
    let probe = run_git_bounded(
        root,
        &base_overrides,
        &["rev-parse", "--is-inside-work-tree"],
        MAX_META_BYTES,
    )?;
    if probe.stdout_truncated
        || !probe.status.success()
        || String::from_utf8_lossy(&probe.stdout).trim() != "true"
    {
        return Err(unavailable(
            "not_git_repository",
            "Workspace is not a Git repository",
        ));
    }

    let overrides = collect_readonly_overrides(root)?;

    let top_out = run_git_bounded(
        root,
        &overrides,
        &["rev-parse", "--show-toplevel"],
        MAX_META_BYTES,
    )?;
    let toplevel = dunce::canonicalize(String::from_utf8_lossy(&top_out.stdout).trim()).ok();
    if top_out.stdout_truncated
        || !top_out.status.success()
        || !toplevel.is_some_and(|top| root.starts_with(top))
    {
        return Err(unavailable(
            "not_git_repository",
            "Workspace is not inside a valid Git work tree",
        ));
    }

    let branch_out = run_git_bounded(
        root,
        &overrides,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        MAX_META_BYTES,
    )?;
    let branch = if !branch_out.stdout_truncated && branch_out.status.success() {
        let name = String::from_utf8_lossy(&branch_out.stdout)
            .trim()
            .to_owned();
        (!name.is_empty()).then_some(name)
    } else {
        None
    };
    let head_out = run_git_bounded(
        root,
        &overrides,
        &["rev-parse", "--quiet", "--verify", "HEAD"],
        MAX_META_BYTES,
    )?;
    let has_head = !head_out.stdout_truncated && head_out.status.success();
    let detached = has_head && branch.is_none();

    let prefix_out = run_git_bounded(
        root,
        &overrides,
        &["rev-parse", "--show-prefix"],
        MAX_META_BYTES,
    )?;
    let prefix = if !prefix_out.stdout_truncated && prefix_out.status.success() {
        String::from_utf8_lossy(&prefix_out.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_owned()
    } else {
        String::new()
    };

    let status_out = run_git_bounded(
        root,
        &overrides,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--ignore-submodules=all",
            "--",
            ".",
        ],
        MAX_STATUS_BYTES,
    )?;
    if !status_out.stdout_truncated && !status_out.status.success() {
        return Err(RpcError::internal_error(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status_out.stderr).trim()
        )));
    }
    let (staged_count, unstaged_count, untracked_count, untracked_paths, status_truncated) =
        parse_porcelain_z(&status_out.stdout, &prefix, status_out.stdout_truncated);

    let diff_args: &[&str] = if has_head {
        &[
            "diff",
            "--relative",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=all",
            "-M",
            "HEAD",
            "--",
            ".",
        ]
    } else {
        &[
            "diff",
            "--relative",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=all",
            "-M",
            "--cached",
            "--",
            ".",
        ]
    };
    let diff_out = run_git_bounded(root, &overrides, diff_args, MAX_DIFF_BYTES)?;
    if !diff_out.stdout_truncated && !diff_out.status.success() {
        return Err(RpcError::internal_error(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&diff_out.stderr).trim()
        )));
    }

    let raw_diff = String::from_utf8_lossy(&diff_out.stdout);
    let (bounded_diff, diff_truncated) =
        truncate_diff_at_file_boundary(&raw_diff, MAX_DIFF_BYTES, diff_out.stdout_truncated);
    let mut truncated = status_truncated || diff_truncated;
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

    let root_dir =
        cap_primitives::fs::open_ambient_dir(root, cap_primitives::ambient_authority()).ok();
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
            root_dir.as_ref(),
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

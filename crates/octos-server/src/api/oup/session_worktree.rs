//! Optional per-session isolated Git worktree lifecycle (`UPCR-2026-R7B3E41C2`).

use super::super::*;
use crate::runtime::session_worktree::{
    WorktreeRecord, branch_claimed_by_other, read_record, storage_dir, write_record,
};
use octos_ui_protocol::ui_protocol::{UiProtocolCapabilities, WorkMode};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{LazyLock, Mutex as StdMutex};
use uuid::Uuid;

pub(in super::super) const FEATURE: &str = "session.worktree.v1";
const METHODS: [&str; 4] = [
    "session/worktree/create",
    "session/worktree/status",
    "session/worktree/handoff",
    "session/worktree/cleanup",
];

/// Lock hierarchy: always acquire `SESSION_LOCKS` before `active_turns` or `REPO_LOCKS`.
/// `WORKTREE_MUTATING_SESSIONS` is a leaf mutex never held across another lock or `.await`.
static SESSION_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));
static REPO_LOCKS: LazyLock<StdMutex<HashMap<PathBuf, Arc<StdMutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));
#[derive(Default)]
struct WorktreeMutatingState {
    sessions: HashMap<SessionKey, usize>,
    roots: HashMap<PathBuf, usize>,
}

static WORKTREE_MUTATING_SESSIONS: LazyLock<StdMutex<WorktreeMutatingState>> =
    LazyLock::new(|| StdMutex::new(WorktreeMutatingState::default()));

pub(in super::super) fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn canon_path(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn collect_worktree_roots(t: &Target) -> Vec<PathBuf> {
    let mut roots = vec![canon_path(&t.parent_root)];
    let default_wt = canon_path(&t.dir().join("wt"));
    if !roots.iter().any(|r| r == &default_wt) {
        roots.push(default_wt);
    }
    if let Some(rec) = t.read() {
        for p in [rec.parent_repo_root, rec.worktree_path] {
            let c = canon_path(&p);
            if !roots.iter().any(|r| r == &c) {
                roots.push(c);
            }
        }
    }
    roots
}

pub(in super::super) fn blocking_turns(session: &SessionKey) -> bool {
    WORKTREE_MUTATING_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .sessions
        .contains_key(session)
}

pub(in super::super) fn is_mutating_session_or_roots(
    wire_id: &SessionKey,
    store_id: &SessionKey,
    roots: &[PathBuf],
) -> bool {
    let mutating = WORKTREE_MUTATING_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if mutating.sessions.contains_key(wire_id)
        || (store_id != wire_id && mutating.sessions.contains_key(store_id))
    {
        return true;
    }
    roots
        .iter()
        .any(|r| mutating.roots.keys().any(|active| paths_overlap(active, r)))
}

struct WorktreeTurnGuard {
    keys: Vec<SessionKey>,
    roots: Vec<PathBuf>,
}

impl WorktreeTurnGuard {
    async fn acquire(
        runtime: &ServerRuntime,
        wire_id: &SessionKey,
        store_id: &SessionKey,
        roots: Vec<PathBuf>,
    ) -> Result<Self, RpcError> {
        let active = runtime.active_turns.lock().await;
        for (sid, turn) in active.iter() {
            if (sid == wire_id || turn.store == *store_id)
                && !matches!(&*turn.state.lock().await, TurnState::Terminal(_))
            {
                return Err(err(-32004, "turn_in_progress", "Wait for turn to finish"));
            }
        }
        if turn_commit::publishing(runtime, wire_id)
            || (store_id != wire_id && turn_commit::publishing(runtime, store_id))
        {
            return Err(err(
                -32004,
                "turn_in_progress",
                "Wait for local commit to finish",
            ));
        }
        if super::snapshot_toggle::is_configuring_session_or_roots(wire_id, store_id, &roots) {
            return Err(err(
                -32004,
                "snapshot_configure_in_progress",
                "Wait for snapshot configuration to finish before changing worktree",
            ));
        }
        let mut keys = vec![wire_id.clone()];
        if store_id != wire_id {
            keys.push(store_id.clone());
        }
        {
            let mut mutating = WORKTREE_MUTATING_SESSIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for k in &keys {
                *mutating.sessions.entry(k.clone()).or_insert(0) += 1;
            }
            for r in &roots {
                *mutating.roots.entry(r.clone()).or_insert(0) += 1;
            }
        }
        Ok(Self { keys, roots })
    }
}

impl Drop for WorktreeTurnGuard {
    fn drop(&mut self) {
        let mut mutating = WORKTREE_MUTATING_SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for k in &self.keys {
            if let Some(count) = mutating.sessions.get_mut(k) {
                if *count <= 1 {
                    mutating.sessions.remove(k);
                } else {
                    *count -= 1;
                }
            }
        }
        for r in &self.roots {
            if let Some(count) = mutating.roots.get_mut(r) {
                if *count <= 1 {
                    mutating.roots.remove(r);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

fn session_lock(dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = SESSION_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(dir.to_path_buf())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn repo_lock(repo_root: &Path) -> Arc<StdMutex<()>> {
    let key = dunce::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut map = REPO_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(StdMutex::new(()))),
    )
}

pub(in super::super) fn is_method(m: &str) -> bool {
    METHODS.contains(&m)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Params {
    session_id: SessionKey,
    session_ref: Option<String>,
    branch: Option<String>,
    mode: Option<String>,
    commit_message: Option<String>,
    cleanup: bool,
    force: bool,
    delete_branch: bool,
}

struct Target {
    profile: String,
    data_dir: PathBuf,
    parent_root: PathBuf,
    key: SessionKey,
}

impl Target {
    fn dir(&self) -> PathBuf {
        storage_dir(&self.data_dir, &self.parent_root, &self.key)
    }
    fn read(&self) -> Option<WorktreeRecord> {
        read_record(&self.data_dir, &self.parent_root, &self.key)
    }
    fn save(&self, r: &WorktreeRecord) -> Result<(), RpcError> {
        write_record(&self.data_dir, &self.parent_root, &self.key, r)
            .map_err(|e| RpcError::internal_error(format!("save worktree metadata failed: {e}")))
    }
}

fn err(code: i64, kind: &str, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg.into()).with_data(json!({ "kind": kind }))
}

fn eligible_root(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
) -> Option<PathBuf> {
    if ws.is_external()
        || ws.session_ingress
        || !ws.server_owns_turns()
        || wm == Some(WorkMode::Chat)
    {
        return None;
    }
    let root = dunce::canonicalize(&op.workspace.as_ref()?.root).ok()?;
    (root.is_dir() && !path_overlaps_chat_folders(st, &root)).then_some(root)
}

pub(in super::super) fn advertise(
    ws: &WsConnection,
    st: &AppState,
    op: &OpenedStore,
    wm: Option<WorkMode>,
    caps: &mut UiProtocolCapabilities,
) {
    if eligible_root(ws, st, op, wm).is_none() {
        return;
    }
    if !caps.supported_features.iter().any(|f| f == FEATURE) {
        caps.supported_features.push(FEATURE.to_owned());
    }
    for m in METHODS {
        if !caps.supported_methods.iter().any(|x| x == m) {
            caps.supported_methods.push(m.to_owned());
        }
    }
}

pub(in super::super) fn effective_git_root(
    st: &AppState,
    profile: &str,
    parent: &Path,
    key: &SessionKey,
) -> PathBuf {
    resolve_session_profile_runtime(st, Some(profile))
        .and_then(|rt| {
            crate::runtime::session_worktree::active_execution_root(&rt.data_dir, parent, key)
        })
        .unwrap_or_else(|| parent.to_path_buf())
}

pub(in super::super) async fn dispatch(
    ws: &WsConnection,
    st: &Arc<AppState>,
    conn_profile: Option<&str>,
    req: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    if ws.is_external() || ws.session_ingress || !ws.server_owns_turns() {
        return Err(err(-32003, "permission_denied", "Worktree unavailable"));
    }
    let p: Params = serde_json::from_value(req.params.clone())
        .map_err(|_| RpcError::invalid_params("Invalid worktree parameters"))?;
    let op = ws
        .resolve_open_store(st, conn_profile, &p.session_id, p.session_ref.as_deref())?
        .ok_or_else(|| err(-32003, "workspace_unavailable", "Open workspace first"))?;
    let parent_root = eligible_root(ws, st, &op, None)
        .ok_or_else(|| err(-32003, "workspace_unavailable", "Worktree unavailable"))?;
    let rt = resolve_session_profile_runtime(st, Some(&op.profile))
        .ok_or_else(|| err(-32004, "profile_unavailable", "Profile unavailable"))?;
    let storage_key = op.ledger.storage_session_id(&op.wire_id);
    let t = Target {
        profile: op.profile,
        data_dir: rt.data_dir.clone(),
        parent_root,
        key: op.wire_id,
    };
    let m = req.method.as_str();
    let mutating = matches!(
        m,
        "session/worktree/create" | "session/worktree/handoff" | "session/worktree/cleanup"
    );
    let sess_mutex = mutating.then(|| session_lock(&t.dir()));
    let _sess_guard = match &sess_mutex {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let _turn_guard = if mutating {
        let roots = collect_worktree_roots(&t);
        Some(WorktreeTurnGuard::acquire(st.server_runtime(), &t.key, &storage_key, roots).await?)
    } else {
        None
    };
    let inv = matches!(m, "session/worktree/create" | "session/worktree/cleanup")
        || (m == "session/worktree/handoff" && p.cleanup);
    let (prof, key, mo) = (t.profile.clone(), t.key.clone(), req.method.clone());
    let res = tokio::task::spawn_blocking(move || match mo.as_str() {
        "session/worktree/create" => create_wt(&t, p.branch),
        "session/worktree/status" => {
            Ok(json!({ "status": "ok", "worktree": t.read().as_ref().map(info_json) }))
        }
        "session/worktree/handoff" => handoff_wt(
            &t,
            p.mode.as_deref().unwrap_or(""),
            p.commit_message,
            p.cleanup,
        ),
        "session/worktree/cleanup" => cleanup_wt(&t, p.force, p.delete_branch),
        _ => Err(RpcError::method_not_found(mo)),
    })
    .await
    .map_err(|e| RpcError::internal_error(format!("worktree task failed: {e}")))??;
    if inv {
        st.session_cache.invalidate(&prof, &key).await;
    }
    Ok(res)
}

fn git_cmd(dir: &Path, ro: bool) -> Command {
    let mut cmd = Command::new("git");
    if ro {
        cmd.arg("--no-optional-locks")
            .env("GIT_OPTIONAL_LOCKS", "0");
    }
    cmd.arg("-C")
        .arg(dunce::simplified(dir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

fn git_out(dir: &Path, ro: bool, args: &[&str]) -> Result<Output, RpcError> {
    git_cmd(dir, ro).args(args).output().map_err(|e| {
        let m = if e.kind() == ErrorKind::NotFound {
            "git not installed".into()
        } else {
            format!("git failed: {e}")
        };
        err(-32004, "git_unavailable", m)
    })
}

fn git_text(dir: &Path, args: &[&str]) -> Option<String> {
    let o = git_cmd(dir, true).args(args).output().ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn git_with_author(dir: &Path, args: &[&str]) -> Result<Output, RpcError> {
    let mut cmd = git_cmd(dir, false);
    for (k, v) in [("user.name", "Octos"), ("user.email", "octos@local")] {
        if git_text(dir, &["config", "--get", k]).is_none() {
            cmd.args(["-c", &format!("{k}={v}")]);
        }
    }
    cmd.args(args)
        .output()
        .map_err(|e| err(-32004, "git_unavailable", format!("git failed: {e}")))
}

fn validate_branch(raw: &str) -> Result<String, RpcError> {
    let b = raw.trim();
    let ok = !b.is_empty()
        && b.len() <= 120
        && !b.starts_with(['-', '/', '.'])
        && !b.ends_with(['/', '.'])
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && b.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'/'));
    ok.then(|| b.to_owned())
        .ok_or_else(|| err(-32602, "invalid_branch", "Invalid Git branch name"))
}

fn parent_branch_oid(parent_repo: &Path, branch: &str) -> Option<String> {
    let full = format!("refs/heads/{branch}");
    git_text(parent_repo, &["rev-parse", "--verify", "--quiet", &full])
}

/// True if `refs/heads/<branch>` already exists in `parent_repo`, or if an
/// ancestor/descendant ref would collide in Git's ref namespace.
fn parent_ref_conflicts(parent_repo: &Path, branch: &str) -> bool {
    if parent_branch_oid(parent_repo, branch).is_some() {
        return true;
    }
    let child_glob = format!("refs/heads/{branch}/*");
    if git_text(parent_repo, &["for-each-ref", "--count=1", &child_glob]).is_some() {
        return true;
    }
    let mut prefix = String::new();
    let parts: Vec<&str> = branch.split('/').collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if parent_branch_oid(parent_repo, &prefix).is_some() {
            return true;
        }
    }
    false
}

fn ownership_conflict(
    branch: &str,
    expected: Option<&str>,
    parent_commit: Option<&str>,
    msg: impl Into<String>,
) -> RpcError {
    RpcError::new(-32004, msg.into()).with_data(json!({
        "kind": "branch_ownership_conflict",
        "branch": branch,
        "expected_commit": expected,
        "parent_commit": parent_commit,
    }))
}

fn verify_branch_ownership(
    parent_repo: &Path,
    branch: &str,
    expected_parent_oid: Option<&str>,
) -> Result<(), RpcError> {
    let current = parent_branch_oid(parent_repo, branch);
    match (expected_parent_oid, current.as_deref()) {
        (None, None) => Ok(()),
        (None, Some(oid)) => Err(ownership_conflict(
            branch,
            None,
            Some(oid),
            format!(
                "Branch '{branch}' already exists in the parent repository; refusing to overwrite"
            ),
        )),
        (Some(exp), Some(cur)) if exp == cur => Ok(()),
        (Some(exp), cur) => Err(ownership_conflict(
            branch,
            Some(exp),
            cur,
            format!(
                "Branch '{branch}' in the parent repository changed externally; refusing to overwrite"
            ),
        )),
    }
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_source_branch_oid(wt_path: &Path, branch: &str) -> Result<String, RpcError> {
    let expected_ref = format!("refs/heads/{branch}");
    let head_ref = git_text(wt_path, &["symbolic-ref", "--quiet", "HEAD"]).ok_or_else(|| {
        ownership_conflict(
            branch,
            None,
            None,
            format!("Worktree HEAD is detached instead of branch '{branch}'"),
        )
    })?;
    if head_ref != expected_ref {
        return Err(ownership_conflict(
            branch,
            None,
            None,
            format!("Worktree switched from '{branch}' to '{head_ref}'; refusing handoff"),
        ));
    }
    let ref_oid = git_text(
        wt_path,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{expected_ref}^{{commit}}"),
        ],
    )
    .filter(|s| is_hex_oid(s))
    .ok_or_else(|| {
        err(
            -32004,
            "handoff_failed",
            "failed to resolve worktree branch commit",
        )
    })?;
    let head_oid = git_text(
        wt_path,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .filter(|s| is_hex_oid(s))
    .ok_or_else(|| {
        err(
            -32004,
            "handoff_failed",
            "failed to resolve worktree HEAD commit",
        )
    })?;
    if ref_oid != head_oid {
        return Err(ownership_conflict(
            branch,
            Some(&head_oid),
            Some(&ref_oid),
            format!("Worktree branch '{branch}' changed during handoff; refusing update"),
        ));
    }
    Ok(ref_oid)
}

/// Non-force session fetch: resolves and locks the expected commit OID directly
/// in the source worktree (never reading shared parent `FETCH_HEAD`), transfers
/// objects via `git fetch`, verifies the source branch did not move and the
/// exact OID exists as a commit in the parent repo, checks fast-forward
/// ancestry when updating, and updates `refs/heads/<branch>` via atomic CAS.
fn fetch_session_branch_owned(
    parent_repo: &Path,
    wt_path: &Path,
    branch: &str,
    expected_parent_oid: Option<&str>,
) -> Result<String, RpcError> {
    verify_branch_ownership(parent_repo, branch, expected_parent_oid)?;
    let expected_src_oid = resolve_source_branch_oid(wt_path, branch)?;
    let src_ref = format!("refs/heads/{branch}");
    let fetch = git_cmd(parent_repo, false)
        .args(["fetch", "--no-tags", "--quiet"])
        .arg(dunce::simplified(wt_path))
        .arg(&src_ref)
        .output()
        .map_err(|e| err(-32004, "git_unavailable", format!("git fetch failed: {e}")))?;
    if !fetch.status.success() {
        return Err(err(
            -32004,
            "handoff_failed",
            format!(
                "fetch failed: {}",
                String::from_utf8_lossy(&fetch.stderr).trim()
            ),
        ));
    }
    let after_src_oid = resolve_source_branch_oid(wt_path, branch)?;
    if after_src_oid != expected_src_oid {
        return Err(ownership_conflict(
            branch,
            Some(&expected_src_oid),
            Some(&after_src_oid),
            format!("Worktree branch '{branch}' moved during fetch; refusing handoff"),
        ));
    }
    let obj_ok = git_out(
        parent_repo,
        true,
        &["cat-file", "-e", &format!("{expected_src_oid}^{{commit}}")],
    )?;
    if !obj_ok.status.success() {
        return Err(err(
            -32004,
            "handoff_failed",
            format!("Expected worktree commit {expected_src_oid} was not fetched into parent"),
        ));
    }
    if let Some(old_oid) = expected_parent_oid {
        let ff = git_out(
            parent_repo,
            true,
            &["merge-base", "--is-ancestor", old_oid, &expected_src_oid],
        )?;
        if !ff.status.success() {
            return Err(ownership_conflict(
                branch,
                Some(old_oid),
                parent_branch_oid(parent_repo, branch).as_deref(),
                format!(
                    "Branch '{branch}' is not a fast-forward of the prior handoff; refusing to force-update"
                ),
            ));
        }
    }
    let full_ref = format!("refs/heads/{branch}");
    let cas_old = expected_parent_oid.unwrap_or("");
    let upd = git_out(
        parent_repo,
        false,
        &["update-ref", &full_ref, &expected_src_oid, cas_old],
    )?;
    if !upd.status.success() {
        return Err(ownership_conflict(
            branch,
            expected_parent_oid,
            parent_branch_oid(parent_repo, branch).as_deref(),
            format!(
                "Branch '{branch}' could not be updated safely in the parent repository: {}",
                String::from_utf8_lossy(&upd.stderr).trim()
            ),
        ));
    }
    Ok(expected_src_oid)
}

fn counts(wt: &Path, base: &str) -> (u32, u32, u32, u32) {
    let ahead = git_text(wt, &["rev-list", "--count", &format!("{base}..HEAD")])
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (mut s, mut u, mut q) = (0u32, 0u32, 0u32);
    let args = [
        "-c",
        "core.quotepath=false",
        "status",
        "--porcelain=v1",
        "-z",
        "-uall",
    ];
    if let Ok(o) = git_cmd(wt, true).args(args).output()
        && o.status.success()
    {
        let mut it = o.stdout.split(|b| *b == 0);
        while let Some(e) = it.next() {
            if e.len() < 3 {
                continue;
            }
            let (x, y) = (e[0] as char, e[1] as char);
            if matches!(x, 'R' | 'C') {
                let _ = it.next();
            }
            if (x, y) == ('?', '?') {
                q += 1;
            } else {
                s += u32::from(!matches!(x, ' ' | '?'));
                u += u32::from(!matches!(y, ' ' | '?'));
            }
        }
    }
    (ahead, s, u, q)
}

fn info_json(r: &WorktreeRecord) -> Value {
    let active = r.is_active();
    let (ahead, s, u, q) = if active {
        counts(&r.worktree_path, &r.base_commit)
    } else {
        (0, 0, 0, 0)
    };
    json!({
        "active": active, "state": if active { r.state.as_str() } else { "cleaned" },
        "branch": r.branch, "base_branch": r.base_branch, "base_commit": r.base_commit,
        "parent_root": r.parent_root.to_string_lossy(), "worktree_path": r.worktree_path.to_string_lossy(),
        "ahead_commits": ahead, "staged_count": s, "unstaged_count": u, "untracked_count": q,
        "dirty": s > 0 || u > 0 || q > 0, "handed_back_mode": r.handed_back_mode,
        "last_handoff_commit": r.last_handoff_commit,
    })
}

fn create_wt(t: &Target, branch_opt: Option<String>) -> Result<Value, RpcError> {
    if let Some(ex) = t.read().filter(WorktreeRecord::is_active) {
        return Ok(json!({ "status": "ok", "worktree": info_json(&ex) }));
    }
    let top = git_out(&t.parent_root, true, &["rev-parse", "--show-toplevel"])?;
    if !top.status.success() {
        return Err(err(-32004, "not_git_repository", "Not a Git repository"));
    }
    let raw_top = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let parent_repo_root = dunce::canonicalize(&raw_top).unwrap_or(raw_top);
    let rlock = repo_lock(&parent_repo_root);
    let _repo_guard = rlock.lock().unwrap_or_else(|e| e.into_inner());

    // Re-check inside repo lock too for idempotency.
    if let Some(ex) = t.read().filter(WorktreeRecord::is_active) {
        return Ok(json!({ "status": "ok", "worktree": info_json(&ex) }));
    }
    let base_commit =
        git_text(&parent_repo_root, &["rev-parse", "--verify", "HEAD"]).ok_or_else(|| {
            err(
                -32004,
                "empty_git_repository",
                "Create an initial commit first",
            )
        })?;
    let base_branch = git_text(&parent_repo_root, &["symbolic-ref", "--short", "HEAD"]);
    let subdir_prefix =
        git_text(&t.parent_root, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    let branch = match branch_opt {
        Some(raw) => {
            let b = validate_branch(&raw)?;
            if parent_ref_conflicts(&parent_repo_root, &b)
                || branch_claimed_by_other(&t.data_dir, &parent_repo_root, &b, &t.key.0)
            {
                return Err(RpcError::new(
                    -32004,
                    format!("Branch '{b}' already exists; choose an unused branch name"),
                )
                .with_data(json!({ "kind": "branch_already_exists", "branch": b })));
            }
            b
        }
        None => {
            let mut chosen = None;
            for _ in 0..8 {
                let candidate = format!("octos/wt-{}", &Uuid::new_v4().simple().to_string()[..8]);
                if !parent_ref_conflicts(&parent_repo_root, &candidate)
                    && !branch_claimed_by_other(
                        &t.data_dir,
                        &parent_repo_root,
                        &candidate,
                        &t.key.0,
                    )
                {
                    chosen = Some(candidate);
                    break;
                }
            }
            chosen.ok_or_else(|| {
                err(
                    -32004,
                    "branch_already_exists",
                    "Could not allocate an unused worktree branch name",
                )
            })?
        }
    };
    let dir = t.dir();
    if dir.join("wt").exists() {
        crate::peers::remove_peer_worktree(&parent_repo_root, &dir);
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| RpcError::internal_error(format!("mkdir failed: {e}")))?;
    let wt_path = dir.join("wt");
    if let Err(d) = crate::peers::create_isolated_git_checkout(&parent_repo_root, &wt_path, &branch)
    {
        crate::peers::remove_peer_worktree(&parent_repo_root, &dir);
        return Err(err(-32004, "worktree_create_failed", d));
    }
    let rec = WorktreeRecord {
        session_id: t.key.0.clone(),
        parent_root: t.parent_root.clone(),
        parent_repo_root,
        subdir_prefix,
        worktree_path: wt_path,
        branch,
        base_branch,
        base_commit,
        state: "active".to_owned(),
        created_at_ms: chrono::Utc::now().timestamp_millis(),
        ..Default::default()
    };
    t.save(&rec)?;
    Ok(json!({ "status": "ok", "worktree": info_json(&rec) }))
}

fn handoff_wt(
    t: &Target,
    mode: &str,
    commit_msg: Option<String>,
    cleanup: bool,
) -> Result<Value, RpcError> {
    if !matches!(mode, "merge" | "keep_branch") {
        return Err(RpcError::invalid_params(
            "mode must be 'merge' or 'keep_branch'",
        ));
    }
    let mut rec = t
        .read()
        .filter(WorktreeRecord::is_active)
        .ok_or_else(|| err(-32004, "worktree_not_found", "No active worktree"))?;
    let rlock = repo_lock(&rec.parent_repo_root);
    let _repo_guard = rlock.lock().unwrap_or_else(|e| e.into_inner());

    // Fail before mutating worktree history if ownership was already lost.
    verify_branch_ownership(
        &rec.parent_repo_root,
        &rec.branch,
        rec.last_handoff_commit.as_deref(),
    )?;

    let (_, s, u, q) = counts(&rec.worktree_path, &rec.base_commit);
    if s > 0 || u > 0 || q > 0 {
        let msg = commit_msg
            .as_deref()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Octos worktree handoff ({})", rec.branch));
        for out in [
            git_out(&rec.worktree_path, false, &["add", "-A"])?,
            git_with_author(&rec.worktree_path, &["commit", "-m", &msg])?,
        ] {
            if !out.status.success() {
                return Err(err(
                    -32004,
                    "handoff_failed",
                    String::from_utf8_lossy(&out.stderr).trim(),
                ));
            }
        }
    }

    let head = fetch_session_branch_owned(
        &rec.parent_repo_root,
        &rec.worktree_path,
        &rec.branch,
        rec.last_handoff_commit.as_deref(),
    )?;

    let mut merged = false;
    if mode == "merge" {
        let preserve = |kind: &str, why: String, extra: Value, r: &mut WorktreeRecord| {
            r.handed_back_mode = Some("keep_branch".to_owned());
            r.last_handoff_commit = Some(head.clone());
            let _ = t.save(r);
            let mut data = json!({ "kind": kind, "branch": r.branch, "commit": head });
            if let (Some(dst), Some(src)) = (data.as_object_mut(), extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            RpcError::new(-32004, format!("{why}; branch '{}' preserved", r.branch)).with_data(data)
        };

        let current_branch = git_text(&rec.parent_repo_root, &["symbolic-ref", "--short", "HEAD"]);
        if rec.base_branch.is_none() || current_branch != rec.base_branch {
            let why = match (&rec.base_branch, &current_branch) {
                (Some(base), Some(cur)) => {
                    format!("Parent repository switched from '{base}' to '{cur}'")
                }
                (Some(base), None) => {
                    format!("Parent repository left '{base}' (detached HEAD)")
                }
                (None, _) => {
                    "Parent repository was created on detached HEAD; cannot auto-merge".to_owned()
                }
            };
            let extra = json!({
                "base_branch": rec.base_branch,
                "current_branch": current_branch,
            });
            return Err(preserve("base_branch_changed", why, extra, &mut rec));
        }

        let st = git_out(&rec.parent_repo_root, true, &["status", "--porcelain"])?;
        if !st.status.success() || !st.stdout.is_empty() {
            return Err(preserve(
                "parent_dirty",
                "Parent workspace dirty".to_owned(),
                json!({}),
                &mut rec,
            ));
        }
        let m = git_with_author(&rec.parent_repo_root, &["merge", "--no-edit", &rec.branch])?;
        if !m.status.success() {
            let _ = git_cmd(&rec.parent_repo_root, false)
                .args(["merge", "--abort"])
                .output();
            return Err(preserve(
                "merge_conflict",
                "Merge conflicted".to_owned(),
                json!({}),
                &mut rec,
            ));
        }
        merged = true;
    }
    rec.handed_back_mode = Some(mode.to_owned());
    rec.last_handoff_commit = Some(head.clone());
    rec.state = if cleanup {
        crate::peers::remove_peer_worktree(&rec.parent_repo_root, &t.dir());
        "cleaned".to_owned()
    } else {
        "handed_back".to_owned()
    };
    t.save(&rec)?;
    Ok(
        json!({ "status": "ok", "mode": mode, "branch": rec.branch, "commit": head, "merged": merged, "cleaned": cleanup, "worktree": info_json(&rec) }),
    )
}

fn cleanup_wt(t: &Target, force: bool, delete_branch: bool) -> Result<Value, RpcError> {
    let mut rec = t
        .read()
        .ok_or_else(|| err(-32004, "worktree_not_found", "No worktree found"))?;
    let rlock = repo_lock(&rec.parent_repo_root);
    let _repo_guard = rlock.lock().unwrap_or_else(|e| e.into_inner());

    if rec.is_active() && !force {
        let (ahead, s, u, q) = counts(&rec.worktree_path, &rec.base_commit);
        let head = git_text(&rec.worktree_path, &["rev-parse", "HEAD"]);
        if s > 0 || u > 0 || q > 0 || (ahead > 0 && rec.last_handoff_commit != head) {
            return Err(RpcError::new(
                -32004,
                "Worktree has uncommitted or un-handed-back changes",
            )
            .with_data(json!({ "kind": "worktree_dirty", "branch": rec.branch })));
        }
    }
    crate::peers::remove_peer_worktree(&rec.parent_repo_root, &t.dir());
    // Only delete the parent branch if this session proved ownership via a
    // prior handoff, parent HEAD is not on that branch, and atomic CAS matches.
    let deleted = if delete_branch
        && let Some(expected_oid) = rec.last_handoff_commit.as_deref()
        && git_text(&rec.parent_repo_root, &["symbolic-ref", "--short", "HEAD"]).as_deref()
            != Some(rec.branch.as_str())
    {
        let full_ref = format!("refs/heads/{}", rec.branch);
        git_cmd(&rec.parent_repo_root, false)
            .args(["update-ref", "-d", &full_ref, expected_oid])
            .output()
            .is_ok_and(|o| o.status.success())
    } else {
        false
    };
    rec.state = "cleaned".to_owned();
    t.save(&rec)?;
    Ok(
        json!({ "status": "ok", "cleaned": true, "branch_deleted": deleted, "worktree": info_json(&rec) }),
    )
}

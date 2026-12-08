//! Scoped team workspace file/search/preview/download APIs, path guards, and revocation helpers (N175).
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeDelta, Utc};
use octos_core::{MAIN_PROFILE_ID, SessionKey};
use octos_store::team_audit::TeamAuditInput;
use octos_store::team_auth::EffectiveGrant;
use octos_store::team_auth_ops::TeamActor;
use octos_ui_protocol::ui_protocol::{RpcError, RpcRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::AppState;
use super::preview::serve_preview_no_follow_blocking;
use super::router::{AuthIdentity, extract_token_parts, resolve_identity_public};
use super::team_auth::{
    TeamAction, TeamFileToken, TeamRevocationEvent, TeamRuntime, is_team_storage_path,
    team_err_to_rpc,
};
use super::ui_protocol_transport::session_workspace_root_for_profile;

pub const TEAM_SCOPE_METHODS: &[&str] = &[
    "team/workspace/files/list",
    "team/workspace/files/search",
    "team/workspace/file/read",
    "team/workspace/file/write",
    "team/workspace/preview/sign",
];

const FILE_TOKEN_TTL: Duration = Duration::from_secs(600);
const MAX_FILE_TOKENS: usize = 4096;
const MAX_READ_BYTES: usize = 2 * 1024 * 1024;
const MAX_SEARCH_FILES: usize = 512;
const MAX_SEARCH_FILE_BYTES: u64 = 64 * 1024;
const MAX_SEARCH_HITS: usize = 100;

pub fn is_method(method: &str) -> bool {
    TEAM_SCOPE_METHODS.contains(&method)
}

fn data_dir_hint(state: &AppState) -> Option<PathBuf> {
    state
        .team_workspaces
        .as_ref()
        .and_then(|t| t.store().roots_dir().parent().and_then(Path::parent))
        .or_else(|| state.config_path.as_deref().and_then(Path::parent))
        .map(Path::to_path_buf)
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "txt" | "md" | "log" | "csv" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

pub fn check_schedule(
    state: &AppState,
    id: &AuthIdentity,
    sid: &SessionKey,
) -> Result<(), RpcError> {
    authorize_session_workspace(state, Some(id), None, sid, TeamAction::Schedule).map(|_| ())
}

pub async fn check_cron_schedule(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    headers: &HeaderMap,
    job_id: Option<&str>,
    session_id: Option<&SessionKey>,
) -> Result<(), RpcError> {
    if let Some(sid) = session_id {
        check_schedule(state, identity, sid)?;
    }
    if let Some(jid) = job_id
        && let Ok(Some(job_sid)) = super::cron_panel::CronApplicationService::new(state.clone())
            .resolve_job_session_id(identity, headers, jid, session_id)
            .await
    {
        check_schedule(state, identity, &job_sid)?;
    }
    Ok(())
}

pub fn allow_session_preview(
    state: &AppState,
    identity: &AuthIdentity,
    profile_id: &str,
    session_id: &str,
) -> bool {
    authorize_session_workspace(
        state,
        Some(identity),
        Some(profile_id),
        &SessionKey(session_id.to_owned()),
        TeamAction::Preview,
    )
    .is_ok()
}

pub fn is_reserved_team_data_dir(state: &AppState, candidate: &str) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    let Some(base) = data_dir_hint(state) else {
        return false;
    };
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    is_team_storage_path(&base, &resolved)
}

pub fn is_team_session(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> bool {
    let Some(root) = resolve_session_root(state, identity, profile_id, session_id) else {
        return false;
    };
    state
        .team_workspaces
        .as_ref()
        .is_some_and(|t| t.store().workspace_for_path(&root).is_some())
        || data_dir_hint(state).is_some_and(|dir| is_team_storage_path(&dir, &root))
}

pub fn deny_personal_session_http(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    session_id: &str,
) -> Option<Response> {
    if is_team_session(state, identity, None, &SessionKey(session_id.to_owned())) {
        return Some(
            (
                StatusCode::FORBIDDEN,
                axum::Json(json!({"error":"shared team sessions require team workspace routes"})),
            )
                .into_response(),
        );
    }
    None
}

pub fn allow_http_file(
    state: &AppState,
    _identity: Option<&AuthIdentity>,
    path: &Path,
    _write: bool,
) -> bool {
    // Personal HTTP file routes must never serve or mutate shared team storage;
    // team workspace files go exclusively through `/api/team/*` and `team/workspace/file/*`.
    let in_team = state
        .team_workspaces
        .as_ref()
        .is_some_and(|t| t.store().workspace_for_path(path).is_some())
        || data_dir_hint(state).is_some_and(|dir| is_team_storage_path(&dir, path));
    !in_team
}

pub fn authorize_path(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    path: &Path,
    action: TeamAction,
) -> Result<Option<EffectiveGrant>, RpcError> {
    if let Some(team) = state.team_workspaces.as_ref()
        && let Some(ws_id) = team.store().workspace_for_path(path)
    {
        return team
            .authorize_workspace(state, identity, &ws_id, action)
            .map(Some);
    }
    if data_dir_hint(state).is_some_and(|dir| is_team_storage_path(&dir, path)) {
        return Err(
            RpcError::permission_denied("team workspaces are not enabled")
                .with_data(json!({ "kind": "team_disabled" })),
        );
    }
    Ok(None)
}

fn resolve_session_root(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_id: Option<&str>,
    session_id: &SessionKey,
) -> Option<PathBuf> {
    let id_profile = match identity {
        Some(AuthIdentity::User { id, .. }) => Some(id.as_str()),
        _ => None,
    };
    for cand in [
        profile_id,
        id_profile,
        session_id.profile_id(),
        Some(MAIN_PROFILE_ID),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(root) =
            session_workspace_root_for_profile(state.server_runtime(), Some(cand), session_id)
        {
            return Some(root);
        }
    }
    None
}

pub fn authorize_session_workspace(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_id: Option<&str>,
    session_id: &SessionKey,
    action: TeamAction,
) -> Result<Option<EffectiveGrant>, RpcError> {
    let Some(root) = resolve_session_root(state, identity, profile_id, session_id) else {
        return Ok(None);
    };
    authorize_path(state, identity, &root, action)
}

pub fn can_read_team_path(state: &AppState, identity: Option<&AuthIdentity>, path: &Path) -> bool {
    authorize_path(state, identity, path, TeamAction::Read).is_ok()
}

pub fn session_matches_revocation(
    state: &AppState,
    identity: Option<&AuthIdentity>,
    profile_id: Option<&str>,
    session_id: &SessionKey,
    event: &TeamRevocationEvent,
) -> bool {
    let Some(team) = state.team_workspaces.as_ref() else {
        return false;
    };
    let Some(ws_id) = resolve_session_root(state, identity, profile_id, session_id)
        .as_deref()
        .and_then(|p| team.store().workspace_for_path(p))
    else {
        return false;
    };
    event
        .workspace_id
        .as_deref()
        .is_none_or(|target| target == ws_id)
}

fn safe_relative_path(raw: &str, allow_empty: bool) -> Result<PathBuf, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if allow_empty {
            Ok(PathBuf::new())
        } else {
            Err(RpcError::invalid_params("path is required"))
        };
    }
    if trimmed.contains('\0') {
        return Err(RpcError::invalid_params("invalid path"));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                if part == ".octos" {
                    return Err(RpcError::permission_denied(
                        "reserved workspace metadata path",
                    ));
                }
                out.push(part);
            }
            Component::CurDir => {}
            _ => return Err(RpcError::invalid_params("path must stay inside workspace")),
        }
    }
    if !allow_empty && out.as_os_str().is_empty() {
        return Err(RpcError::invalid_params("path is required"));
    }
    Ok(out)
}

fn verify_no_symlink_ancestors(root: &Path, rel: &Path) -> Result<(), RpcError> {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RpcError::permission_denied(
                    "symlinks are not permitted in team workspaces",
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return Err(RpcError::internal_error("failed to inspect workspace path")),
        }
    }
    Ok(())
}

fn list_dir_entries(root: &Path, rel: &Path) -> Result<Vec<Value>, RpcError> {
    verify_no_symlink_ancestors(root, rel)?;
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let canonical = std::fs::canonicalize(&dir)
        .map_err(|_| RpcError::invalid_request("directory not found"))?;
    if !canonical.starts_with(root) {
        return Err(RpcError::permission_denied("path escapes workspace root"));
    }
    let mut entries = Vec::new();
    for entry in
        std::fs::read_dir(&canonical).map_err(|e| RpcError::internal_error(e.to_string()))?
    {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if name == ".octos" || name.to_string_lossy().starts_with(".team-tmp-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
            continue;
        }
        let item_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        entries.push(json!({
            "path": item_rel.to_string_lossy(),
            "kind": if meta.is_dir() { "dir" } else { "file" },
            "size": if meta.is_file() { meta.len() } else { 0 },
        }));
    }
    entries.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    Ok(entries)
}

fn search_workspace_files(workspace_id: &str, root: &Path, needle: &str, hits: &mut Vec<Value>) {
    let mut stack = vec![PathBuf::new()];
    let mut visited = 0usize;
    while let Some(rel) = stack.pop() {
        if hits.len() >= MAX_SEARCH_HITS || visited >= MAX_SEARCH_FILES {
            break;
        }
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if hits.len() >= MAX_SEARCH_HITS || visited >= MAX_SEARCH_FILES {
                break;
            }
            let name = entry.file_name();
            if name == ".octos" || name.to_string_lossy().starts_with(".team-tmp-") {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel.join(&name)
            };
            if ft.is_dir() {
                stack.push(child_rel);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            visited += 1;
            let rel_str = child_rel.to_string_lossy().to_string();
            if rel_str.to_ascii_lowercase().contains(needle) {
                hits.push(json!({ "workspace_id": workspace_id, "path": rel_str }));
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > MAX_SEARCH_FILE_BYTES {
                continue;
            }
            if let Ok(bytes) = serve_preview_no_follow_blocking(root, &root.join(&child_rel))
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                for (idx, line) in text.lines().enumerate() {
                    if line.to_ascii_lowercase().contains(needle) {
                        hits.push(json!({
                            "workspace_id": workspace_id,
                            "path": rel_str,
                            "line": idx + 1,
                            "snippet": line.chars().take(160).collect::<String>(),
                        }));
                        break;
                    }
                }
            }
        }
    }
}

#[derive(Default, Deserialize)]
struct ScopeRpcParams {
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    content: Option<String>,
}

fn req<T>(v: Option<T>, name: &str) -> Result<T, RpcError> {
    v.ok_or_else(|| RpcError::invalid_params(format!("{name} is required")))
}

pub async fn rpc(
    state: &Arc<AppState>,
    enabled_on_conn: bool,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    request: &RpcRequest<Value>,
) -> Result<Value, RpcError> {
    let Some(team) = state.team_workspaces.as_ref().filter(|_| enabled_on_conn) else {
        return Err(
            RpcError::permission_denied("team workspaces are not enabled")
                .with_data(json!({ "kind": "team_disabled" })),
        );
    };
    let p: ScopeRpcParams = if request.params.is_null() {
        ScopeRpcParams::default()
    } else {
        serde_json::from_value(request.params.clone())
            .map_err(|e| RpcError::invalid_params(e.to_string()))?
    };
    match request.method.as_str() {
        "team/workspace/files/list" => {
            let ws_id = req(p.workspace_id, "workspace_id")?;
            let grant = team.authorize_workspace(state, identity, &ws_id, TeamAction::Read)?;
            let rel = safe_relative_path(p.path.as_deref().unwrap_or(""), true)?;
            let entries = list_dir_entries(&grant.workspace_root, &rel)?;
            Ok(json!({ "workspace_id": ws_id, "seat": grant.seat, "entries": entries }))
        }
        "team/workspace/files/search" => {
            let (user, created_ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let needle = req(p.query, "query")?.trim().to_ascii_lowercase();
            if needle.is_empty() || needle.len() > 256 {
                return Err(RpcError::invalid_params("query must be 1..256 chars"));
            }
            let grants = team
                .store()
                .list_grants_for_account(&user.id, created_ms)
                .map_err(team_err_to_rpc)?;
            let mut matches = Vec::new();
            for g in grants {
                if p.workspace_id
                    .as_deref()
                    .is_some_and(|w| w != g.workspace_id)
                {
                    continue;
                }
                search_workspace_files(&g.workspace_id, &g.workspace_root, &needle, &mut matches);
            }
            Ok(json!({ "matches": matches }))
        }
        "team/workspace/file/read" => {
            let ws_id = req(p.workspace_id, "workspace_id")?;
            let rel = safe_relative_path(&req(p.path, "path")?, false)?;
            let (user, _) = TeamRuntime::resolve_named_user(state, identity)?;
            let grant = team.authorize_workspace(state, identity, &ws_id, TeamAction::Read)?;
            let bytes = serve_preview_no_follow_blocking(
                &grant.workspace_root,
                &grant.workspace_root.join(&rel),
            )
            .map_err(|_| RpcError::invalid_request("file not found or outside workspace"))?;
            if bytes.len() > MAX_READ_BYTES {
                return Err(RpcError::invalid_request("file exceeds read limit"));
            }
            let content = String::from_utf8(bytes)
                .map_err(|_| RpcError::invalid_request("file is not UTF-8; use download"))?;
            let rel_str = rel.to_string_lossy().into_owned();
            team.audit(TeamAuditInput::allowed(
                &user.id,
                Some(&grant.membership_id),
                Some(&ws_id),
                "file.read",
                Some(&rel_str),
            ));
            Ok(json!({ "workspace_id": ws_id, "path": rel_str, "content": content }))
        }
        "team/workspace/file/write" => {
            let ws_id = req(p.workspace_id, "workspace_id")?;
            let rel = safe_relative_path(&req(p.path, "path")?, false)?;
            let content = req(p.content, "content")?;
            let (user, created_ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let grant = team.authorize_workspace(state, identity, &ws_id, TeamAction::Write)?;
            verify_no_symlink_ancestors(&grant.workspace_root, &rel)?;
            let target = grant.workspace_root.join(&rel);
            let parent = target.parent().unwrap_or(&grant.workspace_root);
            std::fs::create_dir_all(parent).map_err(|e| RpcError::internal_error(e.to_string()))?;
            let canonical_parent = std::fs::canonicalize(parent)
                .map_err(|e| RpcError::internal_error(e.to_string()))?;
            if !canonical_parent.starts_with(&grant.workspace_root) {
                return Err(RpcError::permission_denied("path escapes workspace root"));
            }
            let tmp = canonical_parent.join(format!(".team-tmp-{}", Uuid::new_v4().simple()));
            std::fs::write(&tmp, content.as_bytes())
                .map_err(|e| RpcError::internal_error(e.to_string()))?;
            // Commit-time re-check: refuse commit if account was deleted or member was downgraded/removed mid-write.
            let still_valid = TeamRuntime::resolve_named_user(state, identity).is_ok()
                && team
                    .store()
                    .check_grant_revision(
                        TeamActor {
                            user_id: &user.id,
                            created_ms,
                        },
                        &ws_id,
                        &grant.membership_id,
                        grant.member_revision,
                        grant.grant_revision,
                        true,
                    )
                    .ok()
                    .flatten()
                    .is_some();
            if !still_valid {
                let _ = std::fs::remove_file(&tmp);
                team.audit(TeamAuditInput::denied(
                    &user.id,
                    Some(&grant.membership_id),
                    Some(&ws_id),
                    "file.write",
                    Some(&rel.to_string_lossy()),
                    "team_access_revoked",
                ));
                return Err(
                    RpcError::permission_denied("team write grant revoked before commit")
                        .with_data(json!({ "kind": "team_access_revoked" })),
                );
            }
            std::fs::rename(&tmp, &target).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                RpcError::internal_error(e.to_string())
            })?;
            let rel_str = rel.to_string_lossy().into_owned();
            team.audit(TeamAuditInput::allowed(
                &user.id,
                Some(&grant.membership_id),
                Some(&ws_id),
                "file.write",
                Some(&rel_str),
            ));
            Ok(json!({ "workspace_id": ws_id, "path": rel_str, "bytes": content.len() }))
        }
        "team/workspace/preview/sign" => {
            let ws_id = req(p.workspace_id, "workspace_id")?;
            let rel = safe_relative_path(&req(p.path, "path")?, false)?;
            let (user, created_ms) = TeamRuntime::resolve_named_user(state, identity)?;
            let grant = team.authorize_workspace(state, identity, &ws_id, TeamAction::Preview)?;
            let _ = serve_preview_no_follow_blocking(
                &grant.workspace_root,
                &grant.workspace_root.join(&rel),
            )
            .map_err(|_| RpcError::invalid_request("file not found or outside workspace"))?;
            let bearer = extract_token_parts(headers, None);
            if bearer.is_empty() {
                return Err(RpcError::permission_denied(
                    "bearer session required to sign preview",
                ));
            }
            let mut raw = [0u8; 32];
            getrandom::getrandom(&mut raw)
                .map_err(|_| RpcError::internal_error("entropy failed"))?;
            let token = URL_SAFE_NO_PAD.encode(raw);
            let now = Instant::now();
            let exp_utc = Utc::now() + TimeDelta::seconds(FILE_TOKEN_TTL.as_secs() as i64);
            let mut map = team
                .file_tokens
                .lock()
                .map_err(|_| RpcError::internal_error("token lock"))?;
            map.retain(|_, v| v.expires_at > now);
            if map.len() >= MAX_FILE_TOKENS {
                return Err(RpcError::invalid_request(
                    "too many active team preview tokens",
                ));
            }
            let rel_str = rel.to_string_lossy().into_owned();
            map.insert(
                token.clone(),
                TeamFileToken {
                    issuer_bearer: bearer,
                    user_id: user.id.clone(),
                    account_created_ms: created_ms,
                    membership_id: grant.membership_id.clone(),
                    member_revision: grant.member_revision,
                    workspace_id: ws_id.clone(),
                    grant_revision: grant.grant_revision,
                    rel_path: rel_str.clone(),
                    expires_at: now + FILE_TOKEN_TTL,
                    expires_at_utc: exp_utc,
                },
            );
            team.audit(TeamAuditInput::allowed(
                &user.id,
                Some(&grant.membership_id),
                Some(&ws_id),
                "preview.sign",
                Some(&rel_str),
            ));
            Ok(json!({
                "token": token,
                "preview_url": format!("/api/team/preview/{token}"),
                "download_url": format!("/api/team/download/{token}"),
                "expires_at": exp_utc.to_rfc3339(),
            }))
        }
        _ => Err(RpcError::method_not_found(request.method.clone())),
    }
}

pub async fn serve_preview(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    serve_team_file(state, token, false).await
}

pub async fn serve_download(
    State(state): State<Arc<AppState>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    serve_team_file(state, token, true).await
}

async fn serve_team_file(state: Arc<AppState>, token: String, attachment: bool) -> Response {
    let Some(team) = state.team_workspaces.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let entry = {
        let Ok(mut map) = team.file_tokens.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let Some(e) = map.get(&token).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if e.expires_at <= Instant::now() {
            map.remove(&token);
            return StatusCode::NOT_FOUND.into_response();
        }
        e
    };
    let Some(identity) = resolve_identity_public(&state, &entry.issuer_bearer).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok((user, created_ms)) = TeamRuntime::resolve_named_user(&state, Some(&identity)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if user.id != entry.user_id || created_ms != entry.account_created_ms {
        return StatusCode::FORBIDDEN.into_response();
    }
    let action_name = if attachment {
        "file.download"
    } else {
        "file.preview"
    };
    let Some(grant) = team
        .store()
        .check_grant_revision(
            TeamActor {
                user_id: &user.id,
                created_ms,
            },
            &entry.workspace_id,
            &entry.membership_id,
            entry.member_revision,
            entry.grant_revision,
            false,
        )
        .ok()
        .flatten()
    else {
        if let Ok(mut map) = team.file_tokens.lock() {
            map.remove(&token);
        }
        team.audit(TeamAuditInput::denied(
            &user.id,
            Some(&entry.membership_id),
            Some(&entry.workspace_id),
            action_name,
            Some(&entry.rel_path),
            "team_access_revoked",
        ));
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok(rel) = safe_relative_path(&entry.rel_path, false) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    team.audit(TeamAuditInput::allowed(
        &user.id,
        Some(&grant.membership_id),
        Some(&entry.workspace_id),
        action_name,
        Some(&entry.rel_path),
    ));
    if !attachment {
        let mut resp = super::handlers::serve_preview_file(
            &grant.workspace_root,
            grant.workspace_root.join(&rel),
        )
        .await;
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        return resp;
    }
    let Ok(bytes) =
        serve_preview_no_follow_blocking(&grant.workspace_root, &grant.workspace_root.join(&rel))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(guess_content_type(&rel)),
    );
    resp.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let name: String = rel
        .file_name()
        .map(|n| {
            n.to_string_lossy()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| "download".into());
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    resp
}

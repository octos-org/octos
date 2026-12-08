//! Admin-only, secret-redacted member data export (`GET /api/admin/profiles/{id}/export`).
//!
//! Exports a single portable JSON bundle for a member profile (sanitized profile
//! metadata, user record, sub-accounts, session transcripts, memory markdown
//! files, usage analytics, targeting audit entries, and a relative file
//! inventory). Every secret value is stripped or scrubbed through
//! `octos_core::secret_redaction::redact_secrets_in_value` before leaving the
//! server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use octos_core::secret_redaction::{redact_secrets_in_text, redact_secrets_in_value};
use serde::Serialize;
use serde_json::{Value, json};

use crate::admin_audit_store::AdminAuditQuery;
use crate::api::AppState;
use crate::api::router::AuthIdentity;
use crate::profiles::mask_secrets;
use crate::usage_ledger::{PersistentUsageLedger, USAGE_LEDGER_FILE, UsageQuery};

const EXPORT_SCHEMA_VERSION: u32 = 1;
const MAX_EXPORT_SESSIONS: usize = 256;
const MAX_SESSION_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_SESSION_BYTES: u64 = 8 * 1024 * 1024;
const MAX_MEMORY_FILES: usize = 128;
const MAX_MEMORY_FILE_BYTES: u64 = 256 * 1024;
const MAX_INVENTORY_FILES: usize = 1000;
const MAX_AUDIT_ENTRIES: usize = 500;

#[derive(Debug, Serialize)]
struct ExportedSession {
    file: String,
    bytes: u64,
    entries: Vec<Value>,
}

#[derive(Debug, Serialize)]
struct ExportedMemoryFile {
    path: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct ExportedFileEntry {
    path: String,
    bytes: u64,
}

struct DiskExport {
    sessions: Vec<ExportedSession>,
    sessions_truncated: bool,
    memory: Vec<ExportedMemoryFile>,
    files: Vec<ExportedFileEntry>,
    files_truncated: bool,
}

/// `GET /api/admin/profiles/{id}/export` — export a redacted member data bundle.
pub async fn export_profile_handler(
    State(state): State<Arc<AppState>>,
    identity: Option<axum::Extension<AuthIdentity>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, (StatusCode, String)> {
    let Some(profile_store) = state.profile_store.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "admin not configured".into(),
        ));
    };

    let Some(profile) = profile_store
        .get(&id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err((StatusCode::NOT_FOUND, format!("profile '{id}' not found")));
    };

    let data_dir = profile_store.resolve_data_dir(&profile);
    let mut env_var_keys: Vec<String> = profile.config.env_vars.keys().cloned().collect();
    env_var_keys.sort();
    let mut sanitized_profile = mask_secrets(&profile);
    sanitized_profile.config.env_vars.clear();

    let subs: Vec<Value> = profile_store
        .list_sub_accounts(&id)
        .unwrap_or_default()
        .into_iter()
        .map(|sub| {
            json!({
                "id": sub.id,
                "name": sub.name,
                "enabled": sub.enabled,
                "created_at": sub.created_at,
                "updated_at": sub.updated_at,
            })
        })
        .collect();

    let user = state
        .user_store
        .as_ref()
        .and_then(|store| store.get(&id).ok().flatten());

    let disk_dir = data_dir.clone();
    let disk = tokio::task::spawn_blocking(move || collect_disk_export(&disk_dir))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let usage = if data_dir.join(USAGE_LEDGER_FILE).is_file() {
        match PersistentUsageLedger::open(&data_dir).await {
            Ok(ledger) => ledger
                .analytics(UsageQuery {
                    profile_id: Some(id.clone()),
                    ..Default::default()
                })
                .await
                .ok(),
            Err(_) => None,
        }
    } else {
        None
    };

    let audit_entries = state
        .admin_audit_store
        .as_ref()
        .and_then(|store| {
            store
                .list(AdminAuditQuery {
                    target_id: Some(id.clone()),
                    limit: MAX_AUDIT_ENTRIES,
                    ..Default::default()
                })
                .ok()
        })
        .map(|page| page.entries)
        .unwrap_or_default();

    let raw_payload = json!({
        "schema_version": EXPORT_SCHEMA_VERSION,
        "exported_at": Utc::now().to_rfc3339(),
        "profile_id": id,
        "profile": sanitized_profile,
        "env_var_keys": env_var_keys,
        "user": user,
        "sub_accounts": subs,
        "sessions": {
            "items": disk.sessions,
            "truncated": disk.sessions_truncated,
        },
        "memory": disk.memory,
        "usage": usage,
        "audit_entries": audit_entries,
        "files": {
            "items": disk.files,
            "truncated": disk.files_truncated,
        },
    });
    let redacted = redact_secrets_in_value(&raw_payload);
    let body = serde_json::to_vec_pretty(&redacted)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let auth = identity.as_ref().map(|ext| &ext.0);
    super::admin_audit::record_admin_action(
        &state,
        auth,
        "member.export",
        &id,
        None,
        Some(json!({
            "schema_version": EXPORT_SCHEMA_VERSION,
            "bytes": body.len(),
            "sessions": redacted["sessions"]["items"].as_array().map_or(0, Vec::len),
            "memory_files": redacted["memory"].as_array().map_or(0, Vec::len),
        })),
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let safe_name = sanitize_filename_part(&id);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(disposition) = HeaderValue::from_str(&format!(
        "attachment; filename=\"octos-member-{safe_name}-export.json\""
    )) {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }

    Ok((StatusCode::OK, headers, body).into_response())
}

fn sanitize_filename_part(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "member".to_owned()
    } else {
        cleaned
    }
}

fn collect_disk_export(data_dir: &Path) -> DiskExport {
    if !data_dir.is_dir() {
        return DiskExport {
            sessions: Vec::new(),
            sessions_truncated: false,
            memory: Vec::new(),
            files: Vec::new(),
            files_truncated: false,
        };
    }
    let (sessions, sessions_truncated) = read_sessions(&data_dir.join("sessions"));
    let memory = read_memory_files(data_dir);
    let (files, files_truncated) = walk_inventory(data_dir);
    DiskExport {
        sessions,
        sessions_truncated,
        memory,
        files,
        files_truncated,
    }
}

fn read_sessions(sessions_dir: &Path) -> (Vec<ExportedSession>, bool) {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return (Vec::new(), false);
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();

    let mut out = Vec::new();
    let mut total_bytes = 0u64;
    let mut truncated = false;
    for path in paths {
        if out.len() >= MAX_EXPORT_SESSIONS || total_bytes >= MAX_TOTAL_SESSION_BYTES {
            truncated = true;
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let len = meta.len();
        if len > MAX_SESSION_FILE_BYTES || total_bytes.saturating_add(len) > MAX_TOTAL_SESSION_BYTES
        {
            truncated = true;
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        total_bytes = total_bytes.saturating_add(len);
        let parsed: Vec<Value> = raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| match serde_json::from_str::<Value>(line) {
                Ok(val) => redact_secrets_in_value(&val),
                Err(_) => Value::String(redact_secrets_in_text(line).into_owned()),
            })
            .collect();
        let file = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push(ExportedSession {
            file,
            bytes: len,
            entries: parsed,
        });
    }
    (out, truncated)
}

fn read_memory_files(data_dir: &Path) -> Vec<ExportedMemoryFile> {
    let mut candidates = Vec::new();
    let root_memory = data_dir.join("MEMORY.md");
    if root_memory.exists() {
        candidates.push((String::from("MEMORY.md"), root_memory));
    }
    if let Ok(entries) = std::fs::read_dir(data_dir.join("memory")) {
        let mut sub: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        sub.sort();
        for path in sub {
            if let Some(name) = path.file_name() {
                candidates.push((format!("memory/{}", name.to_string_lossy()), path));
            }
        }
    }
    let mut out = Vec::new();
    for (rel, path) in candidates.into_iter().take(MAX_MEMORY_FILES) {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MEMORY_FILE_BYTES {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push(ExportedMemoryFile {
                path: rel,
                content: redact_secrets_in_text(&text).into_owned(),
            });
        }
    }
    out
}

fn is_excluded_inventory_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.contains("keychain")
        || lower.contains("secrets")
        || lower.ends_with(".key")
        || lower.ends_with(".pem")
        || lower.ends_with("auth.json")
}

fn walk_inventory(root: &Path) -> (Vec<ExportedFileEntry>, bool) {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<ExportedFileEntry>, truncated: &mut bool) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            if out.len() >= MAX_INVENTORY_FILES {
                *truncated = true;
                return;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(base, &path, out, truncated);
                if *truncated {
                    return;
                }
            } else if meta.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if !is_excluded_inventory_path(&rel) {
                    out.push(ExportedFileEntry {
                        path: rel,
                        bytes: meta.len(),
                    });
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut truncated = false;
    walk(root, root, &mut out, &mut truncated);
    (out, truncated)
}

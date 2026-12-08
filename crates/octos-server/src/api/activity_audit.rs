//! Admin-only activity audit query (`GET /api/admin/audit/activity`).
//!
//! Lets administrators filter recorded tool calls and visited sites across
//! members (`profile_id` or transcript `participant`), tool names, normalized
//! hostnames (exact or subdomain), session ids, and time windows. Every site
//! value is reduced to its normalized host (userinfo/query stripped) and every
//! summary is scrubbed through `octos_core::secret_redaction::redact_secrets_in_text`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use octos_core::Message;
use octos_core::secret_redaction::redact_secrets_in_text;
use octos_ui_protocol::ui_protocol::{PayloadV2, UiNotification};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AppState;
use super::ui_protocol_ledger::UiProtocolLedgerEvent;
use crate::admin_audit_store::parse_audit_datetime;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const MAX_FILES_PER_PROFILE: usize = 256;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RECORDS: usize = 20_000;
const MAX_SUMMARY_CHARS: usize = 160;
const MAX_JSON_DEPTH: usize = 16;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ActivityAuditParams {
    pub member: Option<String>,
    pub tool: Option<String>,
    pub site: Option<String>,
    pub session_id: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

struct ParsedQuery {
    member: Option<String>,
    tool: Option<String>,
    site: Option<String>,
    session_id: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
    limit: usize,
    offset: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityAuditEntry {
    pub timestamp: DateTime<Utc>,
    pub member: String,
    pub profile_id: String,
    pub session_id: String,
    pub tool: String,
    pub tool_call_id: String,
    pub sites: Vec<String>,
    pub source: &'static str,
    pub summary: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ActivityAuditFacets {
    pub members: Vec<String>,
    pub tools: Vec<String>,
    pub sites: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ActivityAuditPage {
    pub entries: Vec<ActivityAuditEntry>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub facets: ActivityAuditFacets,
}

#[derive(Debug, Deserialize)]
struct LedgerRow {
    #[serde(default)]
    recorded_at: Option<DateTime<Utc>>,
    event: UiProtocolLedgerEvent,
}

fn non_empty_lower(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn normalize_site_filter(raw: Option<String>) -> Option<String> {
    let trimmed = raw?.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(&trimmed)
        && let Some(host) = parsed.host_str()
    {
        return Some(host.trim_end_matches('.').to_ascii_lowercase());
    }
    let host_part = trimmed
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_matches('.')
        .to_ascii_lowercase();
    (!host_part.is_empty()).then_some(host_part)
}

impl ActivityAuditParams {
    fn parse(self) -> Result<ParsedQuery, String> {
        let from = self
            .from
            .as_deref()
            .map(|s| parse_audit_datetime(s, false))
            .transpose()?;
        let to = self
            .to
            .as_deref()
            .map(|s| parse_audit_datetime(s, true))
            .transpose()?;
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        Ok(ParsedQuery {
            member: non_empty_lower(self.member),
            tool: non_empty_lower(self.tool),
            site: normalize_site_filter(self.site),
            session_id: self
                .session_id
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            from,
            to,
            limit,
            offset: self.offset.unwrap_or(0),
        })
    }
}

/// `GET /api/admin/audit/activity` — query tool calls and visited sites by
/// member, tool, site, session, and time window.
pub async fn list_activity_audit(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ActivityAuditParams>,
) -> Result<Json<ActivityAuditPage>, (StatusCode, String)> {
    let Some(profile_store) = state.profile_store.as_ref() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "admin not configured".into(),
        ));
    };
    let query = params
        .parse()
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;

    let profiles = profile_store
        .list()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let targets: Vec<(String, PathBuf)> = profiles
        .into_iter()
        .map(|p| {
            let dir = profile_store.resolve_data_dir(&p);
            (p.id, dir)
        })
        .collect();

    let page = tokio::task::spawn_blocking(move || scan_activity(targets, &query))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(page))
}

fn scan_activity(targets: Vec<(String, PathBuf)>, query: &ParsedQuery) -> ActivityAuditPage {
    let mut records = Vec::new();
    let mut seen_calls: HashSet<(String, String, String)> = HashSet::new();

    for (profile_id, data_dir) in targets {
        if records.len() >= MAX_RECORDS {
            break;
        }
        scan_profile_sessions(&profile_id, &data_dir, &mut seen_calls, &mut records);
        scan_profile_ledgers(&profile_id, &data_dir, &mut seen_calls, &mut records);
    }

    let mut members = BTreeSet::new();
    let mut tools = BTreeSet::new();
    let mut sites = BTreeSet::new();
    for entry in &records {
        members.insert(entry.member.clone());
        tools.insert(entry.tool.clone());
        for site in &entry.sites {
            sites.insert(site.clone());
        }
    }

    records.retain(|entry| matches_query(entry, query));
    records.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| a.profile_id.cmp(&b.profile_id))
            .then_with(|| a.tool_call_id.cmp(&b.tool_call_id))
    });

    let total = records.len();
    let entries = records
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .collect();

    ActivityAuditPage {
        entries,
        total,
        limit: query.limit,
        offset: query.offset,
        facets: ActivityAuditFacets {
            members: members.into_iter().collect(),
            tools: tools.into_iter().collect(),
            sites: sites.into_iter().collect(),
        },
    }
}

fn matches_query(entry: &ActivityAuditEntry, query: &ParsedQuery) -> bool {
    query.member.as_deref().is_none_or(|m| {
        entry.member.eq_ignore_ascii_case(m) || entry.profile_id.eq_ignore_ascii_case(m)
    }) && query
        .tool
        .as_deref()
        .is_none_or(|t| entry.tool.eq_ignore_ascii_case(t))
        && query
            .site
            .as_deref()
            .is_none_or(|sf| entry.sites.iter().any(|s| site_matches(s, sf)))
        && query
            .session_id
            .as_deref()
            .is_none_or(|s| entry.session_id == s)
        && query.from.is_none_or(|from| entry.timestamp >= from)
        && query.to.is_none_or(|to| entry.timestamp <= to)
}

fn site_matches(host: &str, filter: &str) -> bool {
    if host == filter {
        return true;
    }
    host.len() > filter.len()
        && host.ends_with(filter)
        && host.as_bytes()[host.len() - filter.len() - 1] == b'.'
}

fn read_bounded_file(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

struct RawCall<'a> {
    timestamp: DateTime<Utc>,
    member: String,
    profile_id: &'a str,
    session_id: String,
    tool: String,
    tool_call_id: String,
    args: &'a Value,
    source: &'static str,
}

fn push_record(
    seen: &mut HashSet<(String, String, String)>,
    out: &mut Vec<ActivityAuditEntry>,
    raw: RawCall<'_>,
) {
    if out.len() >= MAX_RECORDS {
        return;
    }
    let key = (
        raw.profile_id.to_owned(),
        raw.session_id.clone(),
        raw.tool_call_id.clone(),
    );
    if !raw.tool_call_id.is_empty() && !seen.insert(key) {
        return;
    }
    out.push(ActivityAuditEntry {
        timestamp: raw.timestamp,
        member: raw.member,
        profile_id: raw.profile_id.to_owned(),
        session_id: raw.session_id,
        tool: raw.tool,
        tool_call_id: raw.tool_call_id,
        sites: extract_sites_from_value(raw.args),
        source: raw.source,
        summary: summarize_tool_args(raw.args),
    });
}

fn scan_profile_sessions(
    profile_id: &str,
    data_dir: &Path,
    seen: &mut HashSet<(String, String, String)>,
    out: &mut Vec<ActivityAuditEntry>,
) {
    let Ok(entries) = std::fs::read_dir(data_dir.join("sessions")) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();

    for path in paths.into_iter().take(MAX_FILES_PER_PROFILE) {
        if out.len() >= MAX_RECORDS {
            break;
        }
        let Some(raw) = read_bounded_file(&path) else {
            continue;
        };
        let session_id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for line in raw.lines() {
            if out.len() >= MAX_RECORDS || !line.contains("tool_calls") {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Message>(line) else {
                continue;
            };
            let Some(calls) = msg.tool_calls else {
                continue;
            };
            let member = msg
                .participant
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(profile_id);
            for call in calls {
                push_record(
                    seen,
                    out,
                    RawCall {
                        timestamp: msg.timestamp,
                        member: member.to_owned(),
                        profile_id,
                        session_id: session_id.clone(),
                        tool: call.name,
                        tool_call_id: call.id,
                        args: &call.arguments,
                        source: "session_transcript",
                    },
                );
            }
        }
    }
}

fn scan_profile_ledgers(
    profile_id: &str,
    data_dir: &Path,
    seen: &mut HashSet<(String, String, String)>,
    out: &mut Vec<ActivityAuditEntry>,
) {
    let Ok(session_dirs) = std::fs::read_dir(data_dir.join("ui-protocol")) else {
        return;
    };
    let mut log_files = Vec::new();
    for dir_entry in session_dirs.flatten() {
        let dir_path = dir_entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(&dir_path) {
            for path in files.flatten().map(|e| e.path()) {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("ledger-") && n.ends_with(".log"))
                {
                    log_files.push(path);
                }
            }
        }
    }
    log_files.sort();

    for path in log_files.into_iter().take(MAX_FILES_PER_PROFILE) {
        if out.len() >= MAX_RECORDS {
            break;
        }
        let Some(raw) = read_bounded_file(&path) else {
            continue;
        };
        for line in raw.lines() {
            if out.len() >= MAX_RECORDS || !line.contains("tool_call_id") {
                continue;
            }
            let Ok(row) = serde_json::from_str::<LedgerRow>(line) else {
                continue;
            };
            let ts = row.recorded_at.unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
            let UiProtocolLedgerEvent::Notification(notif) = row.event else {
                continue;
            };
            let extracted = match notif {
                UiNotification::ToolStarted(ev) => Some((
                    ev.session_id.0,
                    ev.tool_name,
                    ev.tool_call_id,
                    ev.arguments.unwrap_or(Value::Null),
                )),
                UiNotification::EnvelopeV2(env) => match env.envelope.payload {
                    PayloadV2::ToolStart {
                        tool_call_id,
                        name,
                        arguments_preview,
                        write_path,
                    } => {
                        let args = match (arguments_preview, write_path) {
                            (Some(p), _) => {
                                serde_json::from_str::<Value>(&p).unwrap_or(Value::String(p))
                            }
                            (None, Some(path)) => serde_json::json!({ "path": path }),
                            (None, None) => Value::Null,
                        };
                        Some((env.session_id.0, name, tool_call_id, args))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some((session_id, tool, tool_call_id, args)) = extracted {
                push_record(
                    seen,
                    out,
                    RawCall {
                        timestamp: ts,
                        member: profile_id.to_owned(),
                        profile_id,
                        session_id,
                        tool,
                        tool_call_id,
                        args: &args,
                        source: "ui_ledger",
                    },
                );
            }
        }
    }
}

fn next_url_span(text: &str, cursor: usize) -> Option<(usize, usize, &'static str)> {
    let (start, scheme) = ["https://", "http://", "wss://", "ws://"]
        .into_iter()
        .filter_map(|s| text[cursor..].find(s).map(|i| (cursor + i, s)))
        .min_by_key(|(i, _)| *i)?;
    let rest = &text[start..];
    let len = rest
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}' | ',')
        })
        .unwrap_or(rest.len());
    Some((start, start + len, scheme))
}

fn extract_sites_from_value(value: &Value) -> Vec<String> {
    fn walk(val: &Value, depth: usize, out: &mut BTreeSet<String>) {
        if depth >= MAX_JSON_DEPTH {
            return;
        }
        match val {
            Value::String(text) => {
                let mut cursor = 0;
                while let Some((start, end, _)) = next_url_span(text, cursor) {
                    let candidate = text[start..end].trim_end_matches(['.', ';', ':']);
                    if let Ok(parsed) = url::Url::parse(candidate)
                        && let Some(host) = parsed.host_str()
                    {
                        let normalized = host.trim_end_matches('.').to_ascii_lowercase();
                        if !normalized.is_empty() {
                            out.insert(normalized);
                        }
                    }
                    cursor = end.max(start + 1);
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, depth + 1, out)),
            Value::Object(map) => map.values().for_each(|v| walk(v, depth + 1, out)),
            _ => {}
        }
    }
    let mut set = BTreeSet::new();
    walk(value, 0, &mut set);
    set.into_iter().collect()
}

fn sanitize_urls_for_summary(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some((start, end, scheme)) = next_url_span(text, cursor) {
        out.push_str(&text[cursor..start]);
        if let Ok(parsed) = url::Url::parse(&text[start..end])
            && let Some(host) = parsed.host_str()
        {
            out.push_str(parsed.scheme());
            out.push_str("://");
            out.push_str(host);
            if let Some(port) = parsed.port() {
                out.push(':');
                out.push_str(&port.to_string());
            }
        } else {
            out.push_str(scheme);
            out.push_str("[REDACTED]");
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn summarize_tool_args(args: &Value) -> String {
    let raw = if let Some(obj) = args.as_object() {
        let mut parts = Vec::new();
        for key in [
            "url",
            "uri",
            "endpoint",
            "path",
            "file_path",
            "query",
            "command",
        ] {
            if let Some(Value::String(v)) = obj.get(key) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    parts.push(format!("{key}={trimmed}"));
                }
            }
        }
        parts.join(" ")
    } else if let Some(s) = args.as_str() {
        s.trim().to_owned()
    } else {
        String::new()
    };
    if raw.is_empty() {
        return String::new();
    }
    let url_clean = sanitize_urls_for_summary(&raw);
    let redacted = redact_secrets_in_text(&url_clean);
    let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > MAX_SUMMARY_CHARS {
        let mut cut: String = collapsed.chars().take(MAX_SUMMARY_CHARS).collect();
        cut.push('…');
        cut
    } else {
        collapsed
    }
}

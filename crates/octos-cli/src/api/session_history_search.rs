//! UPCR-2026-R0181EB25. A cursor retains ordered identities, never permission
//! decisions or excerpts. Its lifetime and memory are bounded by the connection.
use super::*;
use octos_bus::session::search;
use regex::{Regex, RegexBuilder};
use std::collections::VecDeque;

const PAGE_CANDIDATES: usize = 32;
const MAX_CURSORS: usize = 8;

#[derive(Deserialize)]
#[serde(tag = "work_mode", rename_all = "snake_case", deny_unknown_fields)]
enum Scope {
    Code { cwd: String },
    Chat {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    profile_id: String,
    scope: Scope,
    query: String,
    limit: Option<usize>,
    cursor: Option<String>,
}

#[derive(PartialEq, Eq)]
struct Binding {
    profile: String,
    query: String,
    data_dir: PathBuf,
    store: PathBuf,
    workspace: Option<PathBuf>,
}

struct Snapshot {
    binding: Binding,
    candidates: VecDeque<(SessionKey, PathBuf)>,
    incomplete: bool,
}

#[derive(Default)]
pub(super) struct Cursors(VecDeque<(String, Snapshot)>);

pub(super) fn available(state: &AppState, features: ConnectionUiFeatures) -> bool {
    state.profile_store.is_some()
        && (features.session_chat_workspace_v1
            || (features.session_workspace_cwd && state.session_cache.sessions_in_cwd()))
}

impl Binding {
    fn resolve(
        state: &AppState,
        features: ConnectionUiFeatures,
        profile: String,
        scope: Scope,
        query: String,
    ) -> Result<Self, RpcError> {
        crate::profiles::validate_profile_id(&profile)
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let profiles = profile_store(state)?;
        let record = profiles
            .get(&profile)
            .map_err(|e| RpcError::internal_error(e.to_string()))?
            .filter(|record| record.id == profile)
            .ok_or_else(|| RpcError::permission_denied("profile unavailable"))?;
        let data_dir = dunce::canonicalize(profiles.resolve_data_dir(&record))
            .map_err(|_| runtime_unavailable_error("profile store unavailable"))?;
        let (store, workspace) = match scope {
            Scope::Code { cwd } => {
                let scope = resolve_session_list_cwd_root(
                    state,
                    features,
                    Some(&profile),
                    &SessionListParams {
                        cwd: Some(cwd),
                        ..Default::default()
                    },
                )?
                .ok_or_else(|| RpcError::invalid_params("scoped workspace catalog required"))?;
                if path_overlaps_chat_folders(state, &scope.workspace_root) {
                    return Err(RpcError::permission_denied("reserved chat workspace"));
                }
                (scope.sessions_root, Some(scope.workspace_root))
            }
            Scope::Chat {} if features.session_chat_workspace_v1 => (data_dir.clone(), None),
            _ => return Err(RpcError::invalid_params("chat catalog not negotiated")),
        };
        Ok(Self {
            profile,
            query,
            data_dir,
            store,
            workspace,
        })
    }

    /// Re-resolve membership before inspecting any transcript. A removed chat,
    /// an unusable record, or a newly bound peer cannot contribute a hit.
    fn workspace_for(&self, key: &SessionKey) -> std::io::Result<Option<PathBuf>> {
        if crate::peers::app_binding::resolve_session_app_binding(&self.data_dir.join("peers"), key)
            .is_bound_or_refused()
        {
            return Ok(None);
        }
        Ok(
            match (
                &self.workspace,
                chat_workspace::lookup(&self.data_dir, key)?,
            ) {
                (Some(cwd), None) => Some(cwd.clone()),
                (None, Some(chat)) if chat.profile_id == self.profile => Some(chat.root),
                _ => None,
            },
        )
    }
}

pub(super) async fn page(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    profile: Option<&str>,
    features: ConnectionUiFeatures,
) -> Result<Value, RpcError> {
    if !available(state, features) {
        return Err(RpcError::method_not_supported(
            APPUI_METHOD_SESSION_HISTORY_SEARCH,
        ));
    }
    let params: Params = parse_raw_params(request)?;
    let query = params.query.trim();
    if query.is_empty() || query.len() > 256 || params.profile_id.trim().is_empty() {
        return Err(RpcError::invalid_params(
            "expected a profile and 1–256 UTF-8 bytes of search text",
        ));
    }
    let profile = raw_profile_skill_profile_id(Some(params.profile_id), profile)?;
    let query = query.to_owned();
    let limit = params.limit.unwrap_or(25).clamp(1, 50);
    let cursors = ws.search_cursors.clone();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let binding = Binding::resolve(&state, features, profile, params.scope, query)?;
        let snapshot = match params.cursor {
            Some(cursor) => cursors
                .lock()
                .expect("search cursor lock")
                .take(&cursor, &binding)?,
            None => Snapshot::new(binding),
        };
        snapshot.scan(limit, &cursors)
    })
    .await
    .map_err(|e| runtime_unavailable_error(format!("search worker failed: {e}")))?
}

impl Cursors {
    fn take(&mut self, cursor: &str, binding: &Binding) -> Result<Snapshot, RpcError> {
        let index = self
            .0
            .iter()
            .position(|(token, s)| token == cursor && &s.binding == binding)
            .ok_or_else(|| RpcError::invalid_params("expired or mismatched search cursor"))?;
        Ok(self.0.remove(index).expect("located cursor").1)
    }

    fn save(&mut self, snapshot: Snapshot) -> String {
        if self.0.len() == MAX_CURSORS {
            self.0.pop_front();
        }
        let cursor = uuid::Uuid::new_v4().to_string();
        self.0.push_back((cursor.clone(), snapshot));
        cursor
    }
}

impl Snapshot {
    fn new(binding: Binding) -> Self {
        let (keys, mut incomplete) = search::candidates(&binding.store, &binding.profile);
        let mut candidates = VecDeque::new();
        let mut remaining = 1024 * 1024usize;
        for key in keys {
            match binding.workspace_for(&key) {
                Ok(Some(workspace)) => {
                    let bytes = key.0.len() + workspace.as_os_str().len();
                    let Some(left) = remaining.checked_sub(bytes) else {
                        incomplete = true;
                        break;
                    };
                    remaining = left;
                    candidates.push_back((key, workspace));
                }
                Ok(None) => {}
                Err(_) => incomplete = true,
            }
        }
        Self {
            binding,
            candidates,
            incomplete,
        }
    }

    fn scan(mut self, limit: usize, cursors: &StdMutex<Cursors>) -> Result<Value, RpcError> {
        let binding = &self.binding;
        let pattern = RegexBuilder::new(&regex::escape(&binding.query))
            .case_insensitive(true)
            .build()
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let mode = if binding.workspace.is_some() {
            WorkMode::Code
        } else {
            WorkMode::Chat
        };
        let mut matches = Vec::new();
        for _ in 0..PAGE_CANDIDATES {
            let Some((key, cwd)) = self.candidates.pop_front() else {
                break;
            };
            match binding.workspace_for(&key) {
                Ok(Some(current)) if current == cwd => {}
                Ok(_) => continue,
                Err(_) => {
                    self.incomplete = true;
                    continue;
                }
            }
            match search::read(&binding.store, &key) {
                Ok(Some(session))
                    if WorkMode::from_stored(session.work_mode.as_deref()) == mode =>
                {
                    if let Some((matched, excerpt)) = find_match(&pattern, &session) {
                        matches.push(json!({ "id": key, "profile_id": binding.profile, "workspace_root": cwd,
                            "work_mode": mode, "title": session.title, "matched": matched, "excerpt": excerpt }));
                        if matches.len() == limit {
                            break;
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => self.incomplete = true,
            }
        }
        let incomplete = self.incomplete;
        let next_cursor = (!self.candidates.is_empty())
            .then(|| cursors.lock().expect("search cursor lock").save(self));
        Ok(json!({ "matches": matches, "next_cursor": next_cursor, "incomplete": incomplete }))
    }
}

fn excerpt(pattern: &Regex, text: &str) -> Option<String> {
    let hit = pattern.find(text)?;
    let before = 80.min(240usize.saturating_sub(hit.len()));
    let mut start = hit.start().saturating_sub(before);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Some(octos_core::truncated_utf8(&text[start..], 240, ""))
}

fn find_match(
    pattern: &Regex,
    session: &octos_bus::session::Session,
) -> Option<(&'static str, String)> {
    if let Some(hit) = session.title.as_deref().and_then(|s| excerpt(pattern, s)) {
        return Some(("title", hit));
    }
    session.messages.iter().rev().find_map(|message| {
        let role = match message.role {
            octos_core::MessageRole::User => "user",
            octos_core::MessageRole::Assistant => "assistant",
            _ => return None,
        };
        let content = &message.content;
        let projected;
        let text = if content.trim_start().starts_with('[')
            && let Ok(parts) = serde_json::from_str::<Vec<Value>>(content)
            && parts.iter().any(|part| part.get("type").is_some())
        {
            projected = parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            projected.as_str()
        } else {
            content
        };
        let visible;
        let text = if role == "assistant" && text.contains("<think>") {
            visible = octos_llm::strip_think_tags(text).0;
            visible.as_str()
        } else {
            text
        };
        excerpt(pattern, text).map(|hit| (role, hit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn searches_only_visible_rows_after_cross_segment_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let key = SessionKey::with_profile("work", "api", "notes");
        let folder = root.join("sessions");
        let active = folder.join(octos_bus::SessionManager::bounded_session_file_name(&key));
        let sealed = active.with_extension("segments");
        std::fs::create_dir_all(&sealed).unwrap();
        let stamp = "2026-11-21T01:02:03Z";
        let mut meta = json!({"session_key":key,"updated_at":stamp,"created_at":stamp});
        let user = json!({"role":"user","content":"earlier cerulean","timestamp":stamp});
        let parts = json!([{"type":"thinking","text":"private"},{"type":"text","text":"opaline"},{"type":"image_url","image_url":{"url":"private"}}]);
        let reply = json!({"role":"assistant","content":parts.to_string(),"reasoning_content":"private","timestamp":stamp});
        let trimmed = json!({"role":"user","content":"private","timestamp":stamp});
        std::fs::write(
            sealed.join("000001.jsonl"),
            format!("{meta}\n{user}\n{reply}\n{trimmed}\n"),
        )
        .unwrap();
        meta["sealed_segments"] = 1.into();
        let rollback = json!({"kind":"rollback","at":stamp,"num_turns":1});
        let tool = json!({"role":"tool","content":"private","timestamp":stamp});
        std::fs::write(active, format!("{meta}\n{rollback}\n{tool}\n")).unwrap();
        let (keys, incomplete) = search::candidates(&root, "work");
        assert!(!incomplete);
        assert_eq!(keys.as_slice(), std::slice::from_ref(&key));
        let session = search::read(&root, &key).unwrap().unwrap();
        for (query, expected) in [
            ("private", None),
            ("cerulean", Some("user")),
            ("opaline", Some("assistant")),
        ] {
            assert_eq!(
                find_match(&Regex::new(query).unwrap(), &session).map(|(role, _)| role),
                expected
            );
        }
    }
}

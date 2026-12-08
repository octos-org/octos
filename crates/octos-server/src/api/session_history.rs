//! Read-only catalog across authorized profiles and known workspace stores.
//! Workspace hints are locations to query, never authority or cached sessions.
use super::*;

#[derive(Default, Deserialize)]
struct Params {
    #[serde(default)]
    workspaces: Vec<PathBuf>,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
}

pub(super) async fn list(
    state: &Arc<AppState>,
    identity: Option<&AuthIdentity>,
    request: &RpcRequest<Value>,
    connection_profile_id: Option<&str>,
) -> Result<Value, RpcError> {
    let params: Params = parse_raw_params(request)?;
    if params.workspaces.len() > 128 {
        return Err(RpcError::invalid_params(
            "At most 128 workspace hints are accepted",
        ));
    }
    let store = profile_store(state)?;
    let selected = match params.profile_id {
        Some(id) => Some(raw_profile_skill_profile_id(
            Some(id),
            connection_profile_id,
        )?),
        None => connection_profile_id.map(str::to_owned),
    };
    let profiles = store
        .list()
        .map_err(|e| RpcError::internal_error(e.to_string()))?
        .into_iter()
        .filter(|p| selected.as_ref().is_none_or(|id| id == &p.id))
        .collect::<Vec<_>>();
    let hints = params.workspaces;
    let mut stores = Vec::new();
    let mut unavailable = Vec::new();
    let mut degraded_flat = Vec::new();
    let mut scanned = Vec::new();
    let mut available_hints = std::collections::HashSet::new();
    for profile in profiles {
        let data_dir = store.resolve_data_dir(&profile);
        stores.push((
            profile.id.clone(),
            data_dir.clone(),
            None,
            data_dir.join("peers"),
        ));
        if !state.session_cache.sessions_in_cwd() {
            continue;
        }
        let mut roots = hints.clone();
        roots.extend(
            crate::runtime::workspace_history::load(&data_dir).map_err(|e| {
                RpcError::internal_error(format!("Cannot read workspace history: {e}"))
            })?,
        );
        {
            let workspaces = &state.server_runtime().session_workspaces;
            let entries = workspaces.entries.lock().unwrap_or_else(|e| e.into_inner());
            roots.extend(
                entries
                    .iter()
                    .filter(|((id, session), _)| {
                        id == &profile.id
                            && !crate::peers::app_binding::resolve_session_app_binding(
                                &data_dir.join("peers"),
                                session,
                            )
                            .is_bound_or_refused()
                    })
                    .filter_map(|(_, binding)| binding.value.runtime_hint.clone()),
            );
        }
        roots.sort();
        roots.dedup();
        for root in &roots {
            let canonical = match dunce::canonicalize(root) {
                Ok(p)
                    if validate_session_workspace_allowed(state, Some(&profile.id), &p).is_ok()
                        && crate::api::team_scope::can_read_team_path(state, identity, &p) =>
                {
                    p
                }
                _ => {
                    unavailable.push(root.to_string_lossy().into_owned());
                    continue;
                }
            };
            let project = crate::runtime::session::project_sessions_root(&canonical, &profile.id);
            available_hints.insert(root.to_string_lossy().into_owned());
            scanned.push(canonical.to_string_lossy().into_owned());
            // Diagnose an existing-but-unusable flat entry even when there is
            // no usable users sibling. `symlink_metadata` does not follow links,
            // so dangling and loop links count as existing branches; a symlink
            // to a real directory remains valid because `is_dir` follows it.
            if std::fs::symlink_metadata(project.join("sessions")).is_ok()
                && !project.join("sessions").is_dir()
            {
                degraded_flat.push(root.to_string_lossy().into_owned());
            }
            if project.join("sessions").is_dir() || project.join("users").is_dir() {
                // A validated existing store becomes discoverable after a restart.
                // Never materialize a project or remember a missing store on a read.
                if let Err(error) =
                    crate::runtime::workspace_history::remember(&data_dir, &canonical)
                {
                    tracing::warn!(%error, "could not remember session-history workspace");
                }
                stores.push((
                    profile.id.clone(),
                    project,
                    Some(canonical),
                    data_dir.join("peers"),
                ));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    stores.retain(|(profile, root, _, _)| seen.insert((profile.clone(), root.clone())));
    let busy = active_turn_sessions(&state.server_runtime().active_turns).await;
    let offset = params.offset;
    let limit = params.limit.unwrap_or(100).clamp(1, 200);
    let rows = tokio::task::spawn_blocking(move || {
        let mut rows = Vec::new();
        let mut seen_rows = std::collections::HashMap::new();
        for (profile, root, workspace, peers) in stores {
            if !root.join("sessions").is_dir() && !root.join("users").is_dir() {
                continue;
            }
            let profile_arc: Arc<str> = Arc::from(profile.as_str());
            let workspace_arc: Option<Arc<str>> = workspace
                .as_deref()
                .map(|p| Arc::from(p.to_string_lossy().as_ref()));
            for mut info in crate::api::handlers::list_profile_sessions(&root, &busy, &profile) {
                // History rows do not negotiate `session.work_mode.v1`.
                info.work_mode = None;
                let id = history_session_id(&profile, &info.id);
                // Host-owned peer/context history is not a general account catalog.
                if crate::peers::app_binding::resolve_session_app_binding(
                    &peers,
                    &SessionKey(id.clone()),
                )
                .is_bound_or_refused()
                {
                    continue;
                }
                let candidate = HistoryRow {
                    id: id.clone(),
                    profile_id: Arc::clone(&profile_arc),
                    workspace_root: workspace_arc.clone(),
                    info,
                };
                match seen_rows.entry((Arc::clone(&profile_arc), workspace_arc.clone(), id)) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(rows.len());
                        rows.push(candidate);
                    }
                    std::collections::hash_map::Entry::Occupied(slot) => {
                        let existing = &mut rows[*slot.get()];
                        if cmp_history_row(&candidate, existing).is_lt() {
                            *existing = candidate;
                        }
                    }
                }
            }
        }
        paginate_history_rows(rows, offset, limit)
    })
    .await
    .map_err(|e| RpcError::internal_error(e.to_string()))?;
    scanned.sort();
    scanned.dedup();
    unavailable.sort();
    unavailable.dedup();
    // These are path-level diagnostics. A profile without a runtime must
    // not label a project unavailable when another authorized profile read it.
    unavailable.retain(|root| !available_hints.contains(root));
    unavailable.extend(degraded_flat);
    let next = offset.saturating_add(rows.1.len());
    Ok(
        json!({"sessions":rows.1,"total":rows.0,"next_offset":(next < rows.0).then_some(next),
        "workspaces":scanned,"unavailable_workspaces":unavailable,"coverage":"profile_and_known_workspaces"}),
    )
}

struct HistoryRow {
    id: String,
    profile_id: Arc<str>,
    workspace_root: Option<Arc<str>>,
    info: crate::api::handlers::SessionInfo,
}

fn cmp_history_row(a: &HistoryRow, b: &HistoryRow) -> std::cmp::Ordering {
    b.info
        .updated_at
        .as_deref()
        .cmp(&a.info.updated_at.as_deref())
        .then_with(|| a.profile_id.cmp(&b.profile_id))
        .then_with(|| {
            a.workspace_root
                .as_deref()
                .cmp(&b.workspace_root.as_deref())
        })
        .then_with(|| a.id.cmp(&b.id))
}

fn serialize_history_row(row: HistoryRow) -> Option<Value> {
    let mut value = serde_json::to_value(row.info).ok()?;
    value["id"] = json!(row.id);
    value["profile_id"] = json!(row.profile_id.as_ref());
    value["workspace_root"] = json!(row.workspace_root.as_deref());
    Some(value)
}

fn paginate_history_rows(
    mut rows: Vec<HistoryRow>,
    offset: usize,
    limit: usize,
) -> (usize, Vec<Value>) {
    let total = rows.len();
    if offset >= total || limit == 0 {
        return (total, Vec::new());
    }
    let end = offset.saturating_add(limit).min(total);
    if end < total {
        rows.select_nth_unstable_by(end, cmp_history_row);
        rows.truncate(end);
    }
    if offset > 0 {
        rows.select_nth_unstable_by(offset, cmp_history_row);
    }
    rows[offset..end].sort_unstable_by(cmp_history_row);
    let page = rows
        .drain(offset..end)
        .filter_map(serialize_history_row)
        .collect();
    (total, page)
}

fn history_session_id(profile: &str, id: &str) -> String {
    if id
        .strip_prefix(profile)
        .is_some_and(|rest| rest.starts_with(':'))
    {
        id.to_owned()
    } else if id == "main" {
        format!("{profile}:main")
    } else {
        format!("{profile}:api:{id}")
    }
}

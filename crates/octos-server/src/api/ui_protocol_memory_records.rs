use super::*;
use octos_memory::{RecallStore, RecordDeleteOutcome};
use octos_ui_protocol::ui_protocol::{
    MemoryRecordDeleteResult, MemoryRecordItem, MemoryRecordSourcesResult, MemoryRecordsResult,
};

fn page_limit(limit: Option<usize>) -> Result<usize, RpcError> {
    let limit = limit.unwrap_or(25);
    if (1..=50).contains(&limit) {
        Ok(limit)
    } else {
        Err(RpcError::invalid_params("limit must be between 1 and 50"))
    }
}

// A legacy producer can supply long ids or sources. Shorten a page only
// at an item boundary and resume from the last item actually delivered.
fn fit_page<T: Serialize>(
    mut items: Vec<T>,
    mut cursor: Option<String>,
    key: impl Fn(&T) -> &str,
) -> Result<(Vec<T>, Option<String>), RpcError> {
    let budget = MAX_TEXT_FRAME_BYTES - 4096;
    let mut size = 0;
    for (i, item) in items.iter().enumerate() {
        size += serde_json::to_vec(item).map_err(store_error)?.len() + 1;
        let resume = if i + 1 == items.len() {
            cursor.as_deref()
        } else {
            Some(key(item))
        };
        if size + serde_json::to_vec(&resume).map_err(store_error)?.len() > budget {
            if i == 0 {
                return Err(RpcError::internal_error(
                    "Recall item exceeds the frame budget",
                ));
            }
            cursor = Some(key(&items[i - 1]).to_owned());
            items.truncate(i);
            break;
        }
    }
    if items.is_empty() && serde_json::to_vec(&cursor).map_err(store_error)?.len() > budget {
        return Err(RpcError::internal_error(
            "Recall cursor exceeds the frame budget",
        ));
    }
    Ok((items, cursor))
}

fn store_error(error: impl std::fmt::Display) -> RpcError {
    tracing::warn!(%error, "Recall record management failed");
    RpcError::internal_error("could not access Recall records")
}

pub(super) fn execute(store: &RecallStore, command: UiCommand) -> Result<Value, RpcError> {
    if store.is_degraded() {
        return Err(RpcError::runtime_not_ready(
            "persistent Recall store unavailable",
        ));
    }
    match command {
        UiCommand::MemoryRecords(p) => {
            let (records, next) = store
                .record_page(
                    p.page.cursor.as_deref(),
                    p.source.as_deref(),
                    page_limit(p.page.limit)?,
                )
                .map_err(store_error)?;
            let records = records
                .into_iter()
                .map(|r| {
                    let version = r.content_version().map_err(store_error)?;
                    Ok(MemoryRecordItem {
                        version,
                        id: r.id,
                        kind: r.kind.as_str().into(),
                        source: r.source,
                        title: r.title,
                        abstract_: r.abstract_,
                    })
                })
                .collect::<Result<Vec<_>, RpcError>>()?;
            let (records, next_cursor) = fit_page(records, next, |r| &r.id)?;
            Ok(json!(MemoryRecordsResult {
                records,
                next_cursor
            }))
        }
        UiCommand::MemoryRecordSources(p) => {
            let (sources, next) = store
                .record_sources(p.cursor.as_deref(), page_limit(p.limit)?)
                .map_err(store_error)?;
            let (sources, next_cursor) = fit_page(sources, next, String::as_str)?;
            Ok(json!(MemoryRecordSourcesResult {
                sources,
                next_cursor
            }))
        }
        UiCommand::MemoryRecordDelete(p) => {
            if p.id.trim().is_empty()
                || p.version.len() != 64
                || !p
                    .version
                    .bytes()
                    .all(|b| matches!(b,b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(RpcError::invalid_params(
                    "expected a nonempty record id and a 64-character lowercase hex version",
                ));
            }
            match store
                .delete_record_if_version(&p.id, &p.version)
                .map_err(store_error)?
            {
                RecordDeleteOutcome::Deleted => Ok(json!(MemoryRecordDeleteResult {
                    id: p.id,
                    version: p.version
                })),
                RecordDeleteOutcome::NotFound => Err(RpcError::not_found("memory_record", &p.id)),
                RecordDeleteOutcome::Conflict(current) => {
                    Err(RpcError::version_conflict("memory_record", &p.id, current))
                }
            }
        }
        _ => Err(RpcError::method_not_found(command.method())),
    }
}

pub(super) async fn handle(
    ws: &WsConnection,
    state: &Arc<AppState>,
    headers: &HeaderMap,
    identity: Option<&AuthIdentity>,
    close_on_auth_unavailable: bool,
    id: String,
    command: UiCommand,
) {
    let method = command.method();
    let Some(identity) =
        memory_profile::auth_or_error(ws, identity, close_on_auth_unavailable, &id, method)
    else {
        return;
    };
    let result = async {
        let session = match &command {
            UiCommand::MemoryRecords(p) => &p.page.session_id,
            UiCommand::MemoryRecordSources(p) => &p.session_id,
            UiCommand::MemoryRecordDelete(p) => &p.session_id,
            _ => return Err(RpcError::method_not_found(method)),
        };
        let (_, runtime) =
            resolve_memory_profile_runtime(state, headers, &identity, session.as_deref(), method)
                .await?;
        let recall = runtime.recall.clone();
        tokio::task::spawn_blocking(move || execute(&recall, command))
            .await
            .map_err(store_error)?
    }
    .await;
    match result {
        Ok(body) => send_aux_rpc_result(ws, id, method, body),
        Err(error) => {
            let _ = send_rpc_error(ws, Some(id), error);
        }
    }
}

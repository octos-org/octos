//! UPCR-2026-R36BA863C. A private Chat has one server-owned folder and no
//! shell, connectors or plugin writers. Ordinary Code folders may have an
//! independent shell, for which Core cannot yet promise writer exclusion.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use octos_bus::session::delivery::{
    DeliveryEditRequest, DeliveryEditResult, DeliveryWorkspace, EditError, EditingWorkspace,
    MAX_EDIT_BYTES, edit_format,
};

use octos_ui_protocol::ui_protocol::delivered_text::{Open, Save};

fn rpc_error(error: EditError) -> RpcError {
    use EditError::*;
    let (kind, message) = match error {
        Ineligible => (
            "artifact_not_editable",
            "The original workspace file is unavailable for editing.",
        ),
        Denied => ("artifact_edit_denied", "This session cannot write files."),
        InvalidContent => (
            "artifact_edit_invalid_content",
            "Editing requires complete UTF-8 text up to 256 KiB.",
        ),
        Conflict => (
            "artifact_edit_conflict",
            "The original file changed. Reopen it before saving.",
        ),
        Busy => ("artifact_edit_busy", "This workspace has another writer."),
        Mismatch => (
            "artifact_edit_operation_mismatch",
            "This operation ID belongs to a different edit.",
        ),
        Pending => (
            "artifact_edit_pending",
            "The outcome of an earlier edit is pending.",
        ),
        Storage(error) => {
            tracing::warn!(%error, "could not finish delivered file edit");
            (
                "artifact_edit_pending",
                "The edit could not be confirmed. Retry the same operation.",
            )
        }
    };
    RpcError::invalid_request(message).with_data(json!({ "kind": kind }))
}

fn editing_workspace(root: &Path) -> Result<EditingWorkspace, RpcError> {
    DeliveryWorkspace::open(root)
        .map_err(|_| rpc_error(EditError::Ineligible))?
        .try_edit()
        .map_err(|_| rpc_error(EditError::Busy))
}

async fn finish(
    server_runtime: &ServerRuntime,
    manager: &mut octos_bus::SessionManager,
    workspace: &EditingWorkspace,
    key: &SessionKey,
    request: Option<&DeliveryEditRequest>,
    writable: bool,
) -> Result<Option<Value>, RpcError> {
    let Some(result) = manager
        .save_delivered_text(workspace, key, request, writable, |dir, key, row, seq| {
            record_appui_context_manager_external_record(server_runtime, dir, key, row, seq)
                .map_err(eyre::Report::msg)
        })
        .await
        .map_err(rpc_error)?
    else {
        return Ok(None);
    };

    Ok(Some(receipt(key, &result)))
}

fn receipt(key: &SessionKey, result: &DeliveryEditResult) -> Value {
    json!({"session_id":key,"reference":result.reference,"operation_id":result.operation_id,
        "revision":result.revision,"message_seq":result.message_seq})
}

pub(super) async fn rpc(
    ws: &WsConnection,
    state: &Arc<AppState>,
    request: &RpcRequest<Value>,
    connection_profile: Option<&str>,
    allow_html: bool,
) -> Result<Value, RpcError> {
    if !ws.server_owns_turns() {
        return Err(rpc_error(EditError::Denied));
    }
    let (key, reference, save) = if request.method == super::EDIT_OPEN {
        let p: Open = parse_raw_params(request)?;
        (p.session_id, p.reference, None)
    } else {
        let p: Save = parse_raw_params(request)?;
        if p.content_base64.len() > 4 * MAX_EDIT_BYTES.div_ceil(3) {
            return Err(rpc_error(EditError::InvalidContent));
        }
        let bytes = STANDARD
            .decode(p.content_base64)
            .map_err(|_| rpc_error(EditError::InvalidContent))?;
        let req = DeliveryEditRequest {
            allow_html,
            reference: p.reference.clone(),
            expected_revision: p.expected_revision,
            operation_id: p.operation_id,
            bytes,
        };
        (p.session_id, p.reference, Some(req))
    };
    if !ws.has_live_forwarder(&key) {
        return Err(rpc_error(EditError::Ineligible));
    }
    let mut auth = Box::pin(authorize_existing_session_scope(
        state,
        &key,
        None,
        connection_profile,
        None,
        false,
    ))
    .await?;
    let profile = resolve_session_profile_runtime(state, auth.profile_id.as_deref())
        .ok_or_else(|| rpc_error(EditError::Ineligible))?;
    let chat = chat_workspace::lookup(&profile.data_dir, &key)
        .map_err(|_| rpc_error(EditError::Ineligible))?
        .ok_or_else(|| rpc_error(EditError::Ineligible))?;
    if session_workspace_root_for_profile(state.server_runtime(), Some(&profile.profile_id), &key)
        .as_deref()
        != Some(&chat.root)
        || crate::peers::app_binding::resolve_session_app_binding(
            &profile.data_dir.join("peers"),
            &key,
        )
        .is_bound_or_refused()
    {
        return Err(rpc_error(EditError::Denied));
    }
    if edit_format(Path::new(&reference), allow_html).is_none() {
        return Err(rpc_error(EditError::Ineligible));
    }
    if let Some(req) = save.as_ref()
        && let Some(done) = auth
            ._sessions_guard
            .completed_delivery_edit(&key, req)
            .await
            .map_err(rpc_error)?
    {
        return Ok(receipt(&key, &done));
    }
    let workspace = editing_workspace(&chat.root)?;
    if !chat_writers_coordinated(&profile, &key, &chat.root) {
        return Err(rpc_error(EditError::Busy));
    }
    let writable = effective_permissions_for_session(state, &key, Some(&profile.profile_id))
        .await?
        .file_access
        .allows_write();
    if let Some(req) = save {
        return finish(
            state.server_runtime(),
            &mut auth._sessions_guard,
            &workspace,
            &key,
            Some(&req),
            writable,
        )
        .await?
        .ok_or_else(|| rpc_error(EditError::Pending));
    }
    if !writable {
        return Err(rpc_error(EditError::Denied));
    }
    finish(
        state.server_runtime(),
        &mut auth._sessions_guard,
        &workspace,
        &key,
        None,
        writable,
    )
    .await?;
    let origin = auth
        ._sessions_guard
        .committed_delivery(&key, workspace.workspace(), &reference)
        .await
        .map_err(|e| rpc_error(EditError::Storage(e)))?
        .ok_or_else(|| rpc_error(EditError::Ineligible))?;
    if octos_agent::tools::refuse_git_internal_path(&origin.relative).is_err() {
        return Err(rpc_error(EditError::Ineligible));
    }
    let format = edit_format(&origin.relative, allow_html)
        .ok_or_else(|| rpc_error(EditError::Ineligible))?;
    let snap = origin
        .snapshot(workspace.workspace(), &key, &reference)
        .map_err(|e| {
            rpc_error(if e.kind() == std::io::ErrorKind::InvalidData {
                EditError::InvalidContent
            } else {
                EditError::Conflict
            })
        })?;
    Ok(
        json!({"session_id":key,"reference":reference,"format":format,
        "revision":snap.revision,"content_base64":STANDARD.encode(&snap.bytes)}),
    )
}

pub(super) fn chat_writers_coordinated(
    profile: &crate::runtime::ProfileRuntime,
    key: &SessionKey,
    root: &Path,
) -> bool {
    chat_workspace::has_coordinated_writers(root).unwrap_or(false)
        && !profile
            .tool_specs
            .supervisor()
            .get_active_tasks()
            .iter()
            .any(|task| {
                task.session_key.as_deref() == Some(key.0.as_str())
                    || task.parent_session_key.as_deref() == Some(key.0.as_str())
                    || task.child_session_key.as_deref() == Some(key.0.as_str())
                    || task
                        .workspace_root
                        .as_deref()
                        .is_some_and(|path| Path::new(path).starts_with(root))
            })
}

/// Keep the shared directory lease until this turn returns. Only an
/// interrupted publication needs to take the exclusive lease first.
pub(super) async fn admit_chat_writer(
    state: &Arc<AppState>,
    runtime: &crate::runtime::SessionRuntime,
    root: &Path,
) -> Result<DeliveryWorkspace, RpcError> {
    let key = &runtime.session_key;
    let open_writer = || {
        let work = DeliveryWorkspace::open(root).map_err(|_| rpc_error(EditError::Ineligible))?;
        work.try_writer_lease()
            .map_err(|_| rpc_error(EditError::Busy))?;
        Ok::<_, RpcError>(work)
    };
    let writer = open_writer()?;
    if !octos_bus::SessionManager::pending_delivery_edit(&runtime.sessions_root, key)
        .map_err(|e| rpc_error(e.into()))?
    {
        return Ok(writer);
    }
    drop(writer);
    let workspace = editing_workspace(root)?;
    let mut manager = super::super::session_mutation_proxy::lock_sessions(runtime.sessions.clone())
        .await
        .map_err(|_| rpc_error(EditError::Busy))?;
    let writable = effective_permissions_for_session(state, key, Some(&runtime.profile.profile_id))
        .await?
        .file_access
        .allows_write();
    match finish(
        state.server_runtime(),
        &mut manager,
        &workspace,
        key,
        None,
        writable,
    )
    .await
    {
        Err(error)
            if !writable
                && error
                    .data
                    .as_ref()
                    .and_then(|d| d.get("kind"))
                    .and_then(Value::as_str)
                    == Some("artifact_edit_denied") => {}
        result => {
            result?;
        }
    }
    drop(workspace);
    let writer = open_writer()?;
    if octos_bus::SessionManager::pending_delivery_edit(&runtime.sessions_root, key)
        .map_err(|e| rpc_error(e.into()))?
    {
        return Err(rpc_error(EditError::Pending));
    }
    Ok(writer)
}

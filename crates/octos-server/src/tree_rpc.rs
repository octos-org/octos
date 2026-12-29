//! JSON-RPC 2.0 handlers for single-session tree branching (`session.tree.v1`) and
//! workspace file checkpoints (`session.checkpoints.v1`).

use std::sync::Arc;

use octos_ui_protocol::{
    CommandExpandParams, CommandExpandResult, CommandListParams, CommandListResult, CommandSummary,
    ExtensionListParams, ExtensionListResult, ExtensionSummary, RpcError,
    SessionCheckpointRestoreParams, SessionCheckpointsListParams, SessionCheckpointsListResult,
    SessionTreeGetParams, SessionTreeSwitchParams,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::rpc::{load_session_for_read, load_session_for_write, map_store_err, parse_params};

pub(crate) async fn handle_session_tree_get(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionTreeGetParams = parse_params(params)?;
    let _ = load_session_for_read(state, identity, &p.session_id)?;
    let tree = state
        .store
        .get_session_tree(&p.session_id)
        .map_err(map_store_err)?;
    Ok(serde_json::to_value(tree).unwrap_or(json!({})))
}

pub(crate) async fn handle_session_tree_switch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionTreeSwitchParams = parse_params(params)?;
    let sess = load_session_for_write(state, identity, &p.session_id)?;
    if state.hub.turn_state(&p.session_id).await.running {
        return Err(RpcError::conflict(
            "cannot switch session branch while a turn is running",
        ));
    }
    let manual_summary = p
        .branch_summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_summary = if manual_summary.is_some() {
        manual_summary
    } else if p.summarize {
        let abandoned = state
            .store
            .abandoned_branch_messages(&p.session_id, p.target_message_id.as_deref())
            .map_err(map_store_err)?;
        if abandoned.is_empty() {
            None
        } else {
            let (profile, routes) = state
                .store
                .profile_llm_settings(&sess.profile_id)
                .unwrap_or((None, Vec::new()));
            let model = sess
                .model
                .clone()
                .or_else(|| profile.and_then(|pr| pr.default_model));
            let allow_private = crate::mcp::allow_private_urls(state.config.solo_mode);
            crate::harness_backend::generate_branch_summary(
                routes.first(),
                model.as_deref(),
                allow_private,
                &abandoned,
            )
            .await
        }
    } else {
        None
    };

    let result = state
        .store
        .switch_session_branch(
            &p.session_id,
            p.target_message_id.as_deref(),
            effective_summary.as_deref(),
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if p.inject_summary
        && let Some(sum) = effective_summary.as_deref()
    {
        state
            .store
            .set_pending_branch_summary(&p.session_id, Some(sum))
            .map_err(map_store_err)?;
    }
    // Retire cached harness/OASP provider context so the next turn resumes cleanly on the new branch.
    state.backend.close_session(&p.session_id).await;
    Ok(serde_json::to_value(result).unwrap_or(json!({})))
}

pub(crate) async fn handle_session_checkpoints_list(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionCheckpointsListParams = parse_params(params)?;
    let _ = load_session_for_read(state, identity, &p.session_id)?;
    let checkpoints = state.checkpoints.list_checkpoints(&p.session_id);
    Ok(serde_json::to_value(SessionCheckpointsListResult {
        session_id: p.session_id,
        checkpoints,
    })
    .unwrap_or(json!({})))
}

pub(crate) async fn handle_session_checkpoint_restore(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: SessionCheckpointRestoreParams = parse_params(params)?;
    let _ = load_session_for_write(state, identity, &p.session_id)?;
    if state.hub.turn_state(&p.session_id).await.running {
        return Err(RpcError::conflict(
            "cannot restore workspace checkpoint while a turn is running",
        ));
    }
    let restored = state
        .checkpoints
        .restore_checkpoint(&p.session_id, &p.checkpoint_id)
        .map_err(|e| RpcError::not_found(e.to_string()))?;
    Ok(serde_json::to_value(restored).unwrap_or(json!({})))
}

pub(crate) async fn handle_extension_list(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: ExtensionListParams = parse_params(params)?;
    let sess = load_session_for_read(state, identity, &p.session_id)?;
    let discovered = octos_harness::discover_extensions(
        std::path::Path::new(&sess.workspace_root),
        Some(state.store.data_dir()),
    );
    let extensions = discovered
        .into_iter()
        .map(|ext| {
            let info = ext.info();
            ExtensionSummary {
                name: info.name,
                source: info.source,
                path: info.path,
                tools: info.tools,
                hooks: info.hooks,
            }
        })
        .collect();
    Ok(serde_json::to_value(ExtensionListResult {
        session_id: p.session_id,
        extensions,
    })
    .unwrap_or(json!({})))
}

pub(crate) async fn handle_command_list(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CommandListParams = parse_params(params)?;
    let sess = load_session_for_read(state, identity, &p.session_id)?;
    let commands = octos_harness::discover_prompt_commands(
        std::path::Path::new(&sess.workspace_root),
        Some(state.store.data_dir()),
    )
    .into_iter()
    .map(|c| CommandSummary {
        name: c.info.name,
        description: c.info.description,
        argument_hint: c.info.argument_hint,
        source: c.info.source,
        path: c.info.path,
    })
    .collect();
    Ok(serde_json::to_value(CommandListResult {
        session_id: p.session_id,
        commands,
    })
    .unwrap_or(json!({})))
}

pub(crate) async fn handle_command_expand(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    params: Value,
) -> Result<Value, RpcError> {
    let p: CommandExpandParams = parse_params(params)?;
    let sess = load_session_for_read(state, identity, &p.session_id)?;
    let cmd = octos_harness::find_prompt_command(
        std::path::Path::new(&sess.workspace_root),
        Some(state.store.data_dir()),
        &p.name,
    )
    .ok_or_else(|| RpcError::not_found(format!("command not found: /{}", p.name)))?;
    let prompt = cmd.expand(&p.arguments);
    let command = CommandSummary {
        name: cmd.info.name,
        description: cmd.info.description,
        argument_hint: cmd.info.argument_hint,
        source: cmd.info.source,
        path: cmd.info.path,
    };
    Ok(serde_json::to_value(CommandExpandResult { command, prompt }).unwrap_or(json!({})))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use octos_store::Store;
    use octos_ui_protocol::{UserRole, methods, rpc_error_codes};
    use serde_json::json;

    use crate::auth::AuthIdentity;
    use crate::backend::StubTurnBackend;
    use crate::rpc::dispatch;
    use crate::{AppState, ServerConfig};

    #[tokio::test]
    async fn tree_branching_and_checkpoint_restore_enforce_tenant_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("app.txt"), "initial-v1").unwrap();

        let store = Arc::new(Store::open(dir.path()).unwrap());
        let alice = store
            .create_user("alice@example.com", "Alice", UserRole::User)
            .unwrap();
        let bob = store
            .create_user("bob@example.com", "Bob", UserRole::User)
            .unwrap();
        let alice_id = AuthIdentity {
            user: alice.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let bob_id = AuthIdentity {
            user: bob.clone(),
            is_admin_token: false,
            raw_token: None,
        };

        let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws.clone());
        let state = AppState::new(cfg, store.clone(), Arc::new(StubTurnBackend::new()));

        let (sess, _) = store
            .open_or_create_session(
                Some("ses_branch_test"),
                &alice.id,
                &alice.id,
                &ws.to_string_lossy(),
                None,
                Some("Tree Test"),
            )
            .unwrap();
        let m1 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "user",
                "hello",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let m2 = store
            .append_message(
                &sess.session_id,
                Some("t1"),
                "assistant",
                "path A",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();

        // Bob is denied read/write on Alice's tree and checkpoints.
        let denied = dispatch(
            &state,
            &bob_id,
            methods::SESSION_TREE_GET,
            json!({ "session_id": sess.session_id }),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.code, rpc_error_codes::PERMISSION_DENIED);

        // Alice switches back to m1 and appends path B.
        let sw = dispatch(
            &state,
            &alice_id,
            methods::SESSION_TREE_SWITCH,
            json!({
                "session_id": sess.session_id,
                "target_message_id": m1.id,
                "branch_summary": "Abandoning path A"
            }),
        )
        .await
        .unwrap();
        assert_eq!(sw["active_leaf_id"], m1.id);
        assert_eq!(sw["messages"].as_array().unwrap().len(), 1);

        let _m3 = store
            .append_message(
                &sess.session_id,
                Some("t2"),
                "assistant",
                "path B",
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        let tree = dispatch(
            &state,
            &alice_id,
            methods::SESSION_TREE_GET,
            json!({ "session_id": sess.session_id }),
        )
        .await
        .unwrap();
        assert_eq!(tree["nodes"].as_array().unwrap().len(), 3);
        let node_m2 = tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == m2.id)
            .unwrap();
        assert_eq!(node_m2["branch_summary"], "Abandoning path A");

        // Capture checkpoint, modify file, restore via RPC.
        let chk = state
            .checkpoints
            .capture_before_turn(&sess.session_id, &ws, "t2", "Before edit")
            .unwrap();
        std::fs::write(ws.join("app.txt"), "mutated-v2").unwrap();

        let listed = dispatch(
            &state,
            &alice_id,
            methods::SESSION_CHECKPOINTS_LIST,
            json!({ "session_id": sess.session_id }),
        )
        .await
        .unwrap();
        assert_eq!(listed["checkpoints"].as_array().unwrap().len(), 1);
        assert_eq!(listed["checkpoints"][0]["changed_files"], 1);

        let restored = dispatch(
            &state,
            &alice_id,
            methods::SESSION_CHECKPOINT_RESTORE,
            json!({
                "session_id": sess.session_id,
                "checkpoint_id": chk.checkpoint_id
            }),
        )
        .await
        .unwrap();
        assert_eq!(restored["restored_modified_files"], json!(["app.txt"]));
        assert_eq!(
            std::fs::read_to_string(ws.join("app.txt")).unwrap(),
            "initial-v1"
        );
    }
}

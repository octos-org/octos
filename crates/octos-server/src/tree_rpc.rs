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
    let _lock = state.hub.lock_idle_session(&p.session_id).await?;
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
        .switch_branch(
            &p.session_id,
            p.target_message_id.as_deref(),
            effective_summary.as_deref(),
            p.inject_summary,
        )
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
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
    let state_chk = state.clone();
    let sid = p.session_id.clone();
    let checkpoints =
        tokio::task::spawn_blocking(move || state_chk.checkpoints.list_checkpoints(&sid))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))?;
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
    let lock = state.hub.lock_idle_session(&p.session_id).await?;
    state.backend.close_session(&p.session_id).await;
    let state = state.clone();
    let restored = tokio::task::spawn_blocking(move || {
        let _lock = lock;
        state
            .checkpoints
            .restore_checkpoint(&p.session_id, &p.checkpoint_id)
    })
    .await
    .map_err(|e| RpcError::internal(e.to_string()))?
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

#[cfg(test)]
mod rollback_tests {
    use crate::auth::AuthIdentity;
    use crate::backend::TurnHandle;
    use crate::rpc::dispatch;
    use crate::{AppState, HarnessTurnBackend, ServerConfig};
    use octos_store::Store;
    use octos_ui_protocol::{UserRole, methods};
    use serde_json::json;
    use std::{fs, path::PathBuf, sync::Arc};

    struct Conversation {
        _dir: tempfile::TempDir,
        state: Arc<AppState>,
        auth: AuthIdentity,
        sid: String,
        ws: PathBuf,
    }

    impl Conversation {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws");
            fs::create_dir(&ws).unwrap();
            let store = Arc::new(Store::open(dir.path().join("db")).unwrap());
            let user = store
                .create_user("writer@example.com", "Writer", UserRole::User)
                .unwrap();
            let (session, _) = store
                .open_or_create_session(
                    None,
                    &user.id,
                    &user.id,
                    &ws.to_string_lossy(),
                    None,
                    Some("Rollback"),
                )
                .unwrap();
            let cfg = ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws.clone());
            Self {
                _dir: dir,
                ws,
                auth: AuthIdentity {
                    user,
                    is_admin_token: false,
                    raw_token: None,
                },
                sid: session.session_id,
                state: AppState::new(cfg, store, Arc::new(HarnessTurnBackend::new())),
            }
        }
        fn add(&self, turn: &str, content: &str) -> (String, i64) {
            let m = self
                .state
                .store
                .append_message(&self.sid, Some(turn), "user", content, None, &[], &[], None)
                .unwrap();
            (m.id, m.seq)
        }
        fn write(&self, turn: &str, path: &str) -> (String, i64) {
            self.state
                .checkpoints
                .capture_before_turn(&self.sid, &self.ws, turn, path)
                .unwrap();
            let row = self.add(turn, path);
            fs::write(self.ws.join(path), turn).unwrap();
            self.state.checkpoints.finalize_turn(&self.sid, turn);
            row
        }
        async fn switch(&self, target: &str) {
            dispatch(
                &self.state,
                &self.auth,
                methods::SESSION_TREE_SWITCH,
                json!({"session_id":self.sid,"target_message_id":target}),
            )
            .await
            .unwrap();
        }
        fn active(&self) -> Vec<String> {
            self.state
                .store
                .list_active_branch_messages(&self.sid)
                .unwrap()
                .into_iter()
                .map(|m| m.content)
                .collect()
        }
        async fn rollback(&self, seq: i64) -> serde_json::Value {
            dispatch(
                &self.state,
                &self.auth,
                methods::SESSION_ROLLBACK,
                json!({"session_id":self.sid,"to_seq":seq,"restore_files":true}),
            )
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn rollback_skips_read_only_first_turn_and_restores_the_later_write() {
        let c = Conversation::new();
        let (_, root) = c.add("base", "root");
        c.add("inspect", "read");
        c.write("generate", "slides.txt");
        let resp = c.rollback(root).await;
        let remains = c.ws.join("slides.txt").exists();
        assert_eq!(resp["deleted_messages"], 2);
        assert!(!remains);
    }

    #[tokio::test]
    async fn rollback_must_keep_sibling_deliverables() {
        let c = Conversation::new();
        let (root, seq) = c.add("base", "root");
        let (a, _) = c.write("turn_a", "A.md");
        c.switch(&root).await;
        let (b, _) = c.write("turn_b", "B.md");
        c.switch(&a).await;
        assert_eq!(c.active(), ["root", "A.md"]);
        let resp = c.rollback(seq).await;
        assert_eq!(resp["deleted_messages"], 1);
        c.switch(&b).await;
        let b_exists = c.ws.join("B.md").is_file();
        assert_eq!(c.active(), ["root", "B.md"]);
        assert!(!c.ws.join("A.md").exists());
        assert!(b_exists);
    }

    #[tokio::test]
    async fn rollback_retains_the_history_of_a_surviving_branch() {
        let c = Conversation::new();
        let (_, seq) = c.add("base", "root");
        let (shared, _) = c.add("parent", "shared");
        let (a, _) = c.add("answer_a", "A");
        c.switch(&shared).await;
        let (b, _) = c.add("answer_b", "B");
        c.switch(&a).await;
        let resp = c.rollback(seq).await;
        assert_eq!(resp["deleted_messages"], 1);
        c.switch(&b).await;
        assert_eq!(c.active(), ["root", "shared", "B"]);
    }

    #[tokio::test]
    async fn a_second_switch_does_not_forward_an_unconsumed_summary() {
        let c = Conversation::new();
        let (root, _) = c.add("base", "root");
        let (a, _) = c.add("first", "first");
        c.switch(&root).await;
        let (b, _) = c.add("second", "second");
        dispatch(
            &c.state,
            &c.auth,
            methods::SESSION_TREE_SWITCH,
            json!({"session_id":c.sid,"target_message_id":a,"branch_summary":"for A only","inject_summary":true}),
        ).await.unwrap();
        c.switch(&b).await;
        let pending = c.state.store.take_pending_branch_summary(&c.sid).unwrap();
        assert!(pending.is_none());
    }

    #[tokio::test]
    async fn rollback_on_a_path_conflict_preserves_other_files_and_messages() {
        let c = Conversation::new();
        let (_, root) = c.add("base", "root");
        fs::write(c.ws.join("report.md"), "old").unwrap();
        c.state
            .checkpoints
            .capture_before_turn(&c.sid, &c.ws, "edit", "edit")
            .unwrap();
        c.add("edit", "new output");
        fs::remove_file(c.ws.join("report.md")).unwrap();
        fs::create_dir(c.ws.join("report.md")).unwrap();
        fs::write(c.ws.join("new.md"), "new").unwrap();
        c.state.checkpoints.finalize_turn(&c.sid, "edit");
        let result = dispatch(
            &c.state,
            &c.auth,
            methods::SESSION_ROLLBACK,
            json!({"session_id":c.sid,"to_seq":root,"restore_files":true}),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(c.active(), ["root", "new output"]);
        assert_eq!(fs::read_to_string(c.ws.join("new.md")).unwrap(), "new");
    }

    #[tokio::test]
    async fn later_sibling_edit_wins_and_successive_rollbacks_use_surviving_history() {
        let c = Conversation::new();
        let (root, seq) = c.add("base", "root");
        let (a, _) = c.write("a", "report.md");
        c.switch(&root).await;
        let (b, bseq) = c.write("b", "report.md");
        c.switch(&a).await;
        c.rollback(seq).await;
        assert_eq!(fs::read_to_string(c.ws.join("report.md")).unwrap(), "b");
        c.switch(&b).await;
        c.write("c", "other.md");
        c.write("d", "other.md");
        c.rollback(bseq + 1).await;
        assert_eq!(fs::read_to_string(c.ws.join("other.md")).unwrap(), "c");
        c.rollback(bseq).await;
        assert!(!c.ws.join("other.md").exists());
    }

    #[tokio::test]
    async fn rollback_cannot_delete_files_while_the_writer_is_still_registered() {
        let c = Conversation::new();
        let (_, seq) = c.add("root", "root");
        c.state
            .hub
            .register_turn(&c.sid, &c.auth.user.id, None, TurnHandle::new("writing"))
            .await
            .unwrap();
        c.state
            .checkpoints
            .capture_before_turn(&c.sid, &c.ws, "writing", "notes")
            .unwrap();
        c.add("writing", "notes");
        fs::write(c.ws.join("notes.md"), "draft").unwrap();
        let resp = dispatch(
            &c.state,
            &c.auth,
            methods::SESSION_ROLLBACK,
            json!({"session_id":c.sid,"to_seq":seq,"restore_files":true}),
        )
        .await;
        assert!(c.state.hub.turn_state(&c.sid).await.running);
        c.state.hub.finish_turn(&c.sid, "writing").await;
        let kept = c.ws.join("notes.md").is_file();
        assert!(resp.is_err() && kept && c.active().len() == 2);
    }
}

//! JSON-RPC 2.0 handlers for `notebook/source/*` and `notebook/note/*` (`notebook.v1`).

use std::sync::Arc;

use octos_store::NewNotebookSource;
use octos_ui_protocol::{
    NotebookNoteDeleteParams, NotebookNoteDeleteResult, NotebookNoteListParams,
    NotebookNoteListResult, NotebookNotePromoteParams, NotebookNotePromoteResult,
    NotebookNoteUpsertParams, NotebookNoteUpsertResult, NotebookSourceAddParams,
    NotebookSourceAddResult, NotebookSourceChunksParams, NotebookSourceChunksResult,
    NotebookSourceKind, NotebookSourceListParams, NotebookSourceListResult,
    NotebookSourceRemoveParams, NotebookSourceRemoveResult, NotebookSourceSearchParams,
    NotebookSourceSearchResult, NotebookSourceStatus, NotebookSourceUpdateParams,
    NotebookSourceUpdateResult, RpcError, events, methods,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::notebook_ingest::{chunk_plain_text, count_words, ingest_source};
use crate::rpc::{load_session_for_read, load_session_for_write, map_store_err, parse_params};

pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match method {
        methods::NOTEBOOK_SOURCE_LIST => {
            let p: NotebookSourceListParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let sources = state
                .store
                .list_notebook_sources(&p.session_id)
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(NotebookSourceListResult {
                session_id: p.session_id,
                sources,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_SOURCE_ADD => {
            let p: NotebookSourceAddParams = parse_params(params)?;
            let sess = load_session_for_write(state, identity, &p.session_id)?;
            let ingested = ingest_source(state, identity, &sess, &p).await?;
            let source = state
                .store
                .create_notebook_source(
                    NewNotebookSource {
                        session_id: sess.session_id.clone(),
                        title: ingested.title,
                        kind: p.kind,
                        status: NotebookSourceStatus::Ready,
                        selected: p.selected.unwrap_or(true),
                        mime_type: ingested.mime_type,
                        file_handle: p.file_handle,
                        workspace_path: p.workspace_path,
                        source_url: matches!(p.kind, NotebookSourceKind::Url)
                            .then_some(p.url)
                            .flatten(),
                        sensitivity_label: p.sensitivity_label,
                        page_count: ingested.page_count,
                        word_count: ingested.word_count,
                        error_message: None,
                    },
                    &ingested.chunks,
                )
                .map_err(map_store_err)?;
            state.hub.emit_session_event(
                &sess.session_id,
                None,
                events::NOTEBOOK_SOURCE_UPDATED,
                json!({ "action": "added", "source": source }),
            );
            Ok(serde_json::to_value(NotebookSourceAddResult { source }).unwrap_or(json!({})))
        }
        methods::NOTEBOOK_SOURCE_UPDATE => {
            let p: NotebookSourceUpdateParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let source = state
                .store
                .update_notebook_source(
                    &p.session_id,
                    &p.source_id,
                    p.title.as_deref(),
                    p.selected,
                    p.sensitivity_label.as_deref(),
                )
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found(format!("source not found: {}", p.source_id)))?;
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_SOURCE_UPDATED,
                json!({ "action": "updated", "source": source }),
            );
            Ok(serde_json::to_value(NotebookSourceUpdateResult { source }).unwrap_or(json!({})))
        }
        methods::NOTEBOOK_SOURCE_REMOVE => {
            let p: NotebookSourceRemoveParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let removed = state
                .store
                .remove_notebook_source(&p.session_id, &p.source_id)
                .map_err(map_store_err)?;
            if !removed {
                return Err(RpcError::not_found(format!(
                    "source not found: {}",
                    p.source_id
                )));
            }
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_SOURCE_UPDATED,
                json!({ "action": "removed", "source_id": p.source_id }),
            );
            Ok(serde_json::to_value(NotebookSourceRemoveResult {
                ok: true,
                source_id: p.source_id,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_SOURCE_SEARCH => {
            let p: NotebookSourceSearchParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let allowed_ids = if let Some(ids) = &p.source_ids {
                state
                    .store
                    .validate_session_source_ids(&p.session_id, ids)
                    .map_err(|e| RpcError::permission_denied(e.to_string()))?
            } else {
                state
                    .store
                    .list_notebook_sources(&p.session_id)
                    .map_err(map_store_err)?
                    .into_iter()
                    .map(|s| s.id)
                    .collect()
            };
            let hits = state
                .store
                .search_notebook_chunks(
                    &p.session_id,
                    &allowed_ids,
                    &p.query,
                    p.limit.unwrap_or(10),
                )
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(NotebookSourceSearchResult {
                session_id: p.session_id,
                query: p.query,
                hits,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_SOURCE_CHUNKS => {
            let p: NotebookSourceChunksParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            if p.source_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
                && p.around_chunk_id
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                return Err(RpcError::invalid_params(
                    "source_id or around_chunk_id is required",
                ));
            }
            let res = state
                .store
                .read_notebook_source_chunks(
                    &p.session_id,
                    p.source_id.as_deref(),
                    p.around_chunk_id.as_deref(),
                    p.window.unwrap_or(1),
                    p.offset.unwrap_or(0),
                    p.limit.unwrap_or(20),
                )
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("notebook source or chunk not found"))?;
            Ok(serde_json::to_value(NotebookSourceChunksResult {
                session_id: p.session_id,
                source_id: res.source_id,
                source_title: res.source_title,
                total_chunks: res.total_chunks,
                highlight_chunk_id: res.highlight_chunk_id,
                chunks: res.chunks,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_NOTE_LIST => {
            let p: NotebookNoteListParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let notes = state
                .store
                .list_notebook_notes(&p.session_id)
                .map_err(map_store_err)?;
            Ok(serde_json::to_value(NotebookNoteListResult {
                session_id: p.session_id,
                notes,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_NOTE_UPSERT => {
            let p: NotebookNoteUpsertParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let note = state
                .store
                .save_notebook_note(
                    &p.session_id,
                    p.note_id.as_deref(),
                    &p.title,
                    &p.content_markdown,
                    &p.citations,
                    p.if_updated_at,
                )
                .map_err(map_store_err)?
                .ok_or_else(|| {
                    if p.if_updated_at.is_some() {
                        RpcError::conflict("This note changed or was deleted. Review the latest version before saving your draft.")
                    } else {
                        RpcError::invalid_params("Note not found in this session")
                    }
                })?;
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_NOTE_UPDATED,
                json!({ "action": "upserted", "note": note }),
            );
            Ok(serde_json::to_value(NotebookNoteUpsertResult { note }).unwrap_or(json!({})))
        }
        methods::NOTEBOOK_NOTE_DELETE => {
            let p: NotebookNoteDeleteParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let deleted = state
                .store
                .delete_notebook_note(&p.session_id, &p.note_id)
                .map_err(map_store_err)?;
            if !deleted {
                return Err(RpcError::not_found(format!(
                    "note not found: {}",
                    p.note_id
                )));
            }
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_NOTE_UPDATED,
                json!({ "action": "deleted", "note_id": p.note_id }),
            );
            Ok(serde_json::to_value(NotebookNoteDeleteResult {
                ok: true,
                note_id: p.note_id,
            })
            .unwrap_or(json!({})))
        }
        methods::NOTEBOOK_NOTE_PROMOTE_TO_SOURCE => {
            let p: NotebookNotePromoteParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let existing = state
                .store
                .get_notebook_note(&p.session_id, &p.note_id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found(format!("note not found: {}", p.note_id)))?;
            let chunks = chunk_plain_text(&existing.content_markdown, None, 0);
            if chunks.is_empty() {
                return Err(RpcError::invalid_params(
                    "cannot promote an empty note to a source",
                ));
            }
            let title = p
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&existing.title)
                .to_string();
            let word_count = count_words(&existing.content_markdown);
            let existing_promoted = match existing.promoted_source_id.as_deref() {
                Some(sid) => state
                    .store
                    .replace_notebook_source_content(
                        &p.session_id,
                        sid,
                        &title,
                        word_count,
                        &chunks,
                    )
                    .map_err(map_store_err)?,
                None => None,
            };
            let (source, action) = if let Some(updated_source) = existing_promoted {
                (updated_source, "updated")
            } else {
                let created = state
                    .store
                    .create_notebook_source(
                        NewNotebookSource {
                            session_id: p.session_id.clone(),
                            title,
                            kind: NotebookSourceKind::Note,
                            status: NotebookSourceStatus::Ready,
                            selected: true,
                            mime_type: Some("text/markdown".into()),
                            file_handle: None,
                            workspace_path: None,
                            source_url: None,
                            sensitivity_label: None,
                            page_count: None,
                            word_count,
                            error_message: None,
                        },
                        &chunks,
                    )
                    .map_err(map_store_err)?;
                (created, "added")
            };
            let note = state
                .store
                .set_notebook_note_promoted_source(&p.session_id, &p.note_id, &source.id)
                .map_err(map_store_err)?
                .ok_or_else(|| RpcError::not_found("note vanished during promote"))?;
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_SOURCE_UPDATED,
                json!({ "action": action, "source": source }),
            );
            state.hub.emit_session_event(
                &p.session_id,
                None,
                events::NOTEBOOK_NOTE_UPDATED,
                json!({ "action": "promoted", "note": note }),
            );
            Ok(
                serde_json::to_value(NotebookNotePromoteResult { note, source })
                    .unwrap_or(json!({})),
            )
        }
        _ => Err(RpcError::method_not_found(method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::stream::{self, BoxStream};
    use octos_harness::Block;
    use octos_llm::{Event, LlmProvider, Request, StopReason, Usage};
    use octos_store::Store;
    use octos_ui_protocol::{TeamSeat, UserRole, rpc_error_codes};

    use crate::ServerConfig;
    use crate::harness_backend::HarnessTurnBackend;
    use crate::notebook::NOTEBOOK_RETRIEVE_TOOL;
    use crate::rpc;

    struct StrictGroundingCaptureProvider {
        seen_tool_names: Arc<StdMutex<Vec<Vec<String>>>>,
        step: AtomicUsize,
    }

    impl LlmProvider for StrictGroundingCaptureProvider {
        fn stream(&self, req: Request) -> BoxStream<'static, Result<Event, octos_llm::Error>> {
            let names: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
            self.seen_tool_names.lock().unwrap().push(names);
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            if step == 0 {
                let call = octos_llm::ToolCall {
                    id: "tc_nb_1".into(),
                    name: NOTEBOOK_RETRIEVE_TOOL.into(),
                    arguments: json!({ "query": "ARR", "limit": 4 }),
                    signature: None,
                    invalid_arguments: false,
                };
                let events = vec![
                    Ok(Event::Usage(Usage::default())),
                    Ok(Event::Done {
                        reason: StopReason::ToolUse,
                        blocks: vec![Block::ToolCall(call)],
                    }),
                ];
                Box::pin(stream::iter(events))
            } else {
                let reply = "According to the report, Q3 ARR reached $48M [1].".to_string();
                let events = vec![
                    Ok(Event::TextDelta(reply.clone())),
                    Ok(Event::Usage(Usage::default())),
                    Ok(Event::Done {
                        reason: StopReason::EndTurn,
                        blocks: vec![Block::Text { text: reply }],
                    }),
                ];
                Box::pin(stream::iter(events))
            }
        }
    }

    #[tokio::test]
    async fn notebook_rbac_strict_tool_isolation_and_citation_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());

        let seen_tools = Arc::new(StdMutex::new(Vec::<Vec<String>>::new()));
        let provider = Arc::new(StrictGroundingCaptureProvider {
            seen_tool_names: seen_tools.clone(),
            step: AtomicUsize::new(0),
        });
        let backend = Arc::new(
            HarnessTurnBackend::with_provider(provider)
                .with_store(store.clone())
                .with_allow_full_permission(false),
        );
        let state = AppState::new(
            ServerConfig::new("127.0.0.1:0".parse().unwrap(), false, ws),
            store.clone(),
            backend,
        );

        let owner = store
            .create_user("owner@corp.example", "Owner", UserRole::Admin)
            .unwrap();
        let reviewer = store
            .create_user("rev@corp.example", "Reviewer", UserRole::User)
            .unwrap();
        let intruder = store
            .create_user("other@corp.example", "Intruder", UserRole::User)
            .unwrap();
        store.set_team_owner(&owner.id).unwrap();
        let tws = store
            .create_team_workspace(&owner.id, "Finance NB", None)
            .unwrap();
        let (_inv, tok) = store
            .create_invitation(
                &owner.id,
                &reviewer.email,
                &tws.workspace_id,
                TeamSeat::Reviewer,
            )
            .unwrap();
        store
            .accept_invitation(
                &tok,
                octos_store::TeamActor {
                    user_id: &reviewer.id,
                    created_ms: reviewer.created_at.timestamp_millis(),
                },
                &reviewer.email,
            )
            .unwrap();

        let owner_id = AuthIdentity {
            user: owner,
            is_admin_token: false,
            raw_token: None,
        };
        let reviewer_id = AuthIdentity {
            user: reviewer,
            is_admin_token: false,
            raw_token: None,
        };
        let intruder_id = AuthIdentity {
            user: intruder,
            is_admin_token: false,
            raw_token: None,
        };

        // Open a Notebook session inside the team workspace
        let opened = rpc::dispatch(
            &state,
            &owner_id,
            methods::SESSION_OPEN,
            json!({ "team_workspace_id": tws.workspace_id, "work_mode": "notebook", "title": "Q3 Review" }),
        )
        .await
        .unwrap();
        let sid = opened["session"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(opened["session"]["work_mode"], "notebook");

        // Owner adds a 2-page PDF-style source
        let added = rpc::dispatch(
            &state,
            &owner_id,
            methods::NOTEBOOK_SOURCE_ADD,
            json!({
                "session_id": sid,
                "kind": "note",
                "title": "Q3-Board.pdf",
                "pages": [
                    { "page": 1, "text": "Executive summary." },
                    { "page": 2, "text": "Enterprise ARR reached $48M in Q3." }
                ]
            }),
        )
        .await
        .unwrap();
        let src_id = added["source"]["id"].as_str().unwrap().to_string();
        assert_eq!(added["source"]["page_count"], 2);

        // Reviewer can read/search sources, but CANNOT mutate sources or notes
        let listed = rpc::dispatch(
            &state,
            &reviewer_id,
            methods::NOTEBOOK_SOURCE_LIST,
            json!({ "session_id": sid }),
        )
        .await
        .unwrap();
        assert_eq!(listed["sources"].as_array().unwrap().len(), 1);

        let rev_add_err = rpc::dispatch(
            &state,
            &reviewer_id,
            methods::NOTEBOOK_SOURCE_ADD,
            json!({ "session_id": sid, "kind": "note", "text": "denied" }),
        )
        .await
        .unwrap_err();
        assert_eq!(rev_add_err.code, rpc_error_codes::PERMISSION_DENIED);

        // Intruder cannot even list or search
        let intr_err = rpc::dispatch(
            &state,
            &intruder_id,
            methods::NOTEBOOK_SOURCE_SEARCH,
            json!({ "session_id": sid, "query": "ARR" }),
        )
        .await
        .unwrap_err();
        assert_eq!(intr_err.code, rpc_error_codes::PERMISSION_DENIED);

        // SSRF check: non-solo URL fetch to loopback is rejected
        let ssrf_err = rpc::dispatch(
            &state,
            &owner_id,
            methods::NOTEBOOK_SOURCE_ADD,
            json!({ "session_id": sid, "kind": "url", "url": "http://127.0.0.1:8080/secret" }),
        )
        .await
        .unwrap_err();
        assert_eq!(ssrf_err.code, rpc_error_codes::PERMISSION_DENIED);

        // Run a StrictSources turn and verify tool isolation + persisted citation
        rpc::dispatch(
            &state,
            &owner_id,
            methods::TURN_START,
            json!({
                "session_id": sid,
                "input": "What was Q3 ARR?",
                "grounding_mode": "strict_sources",
                "source_ids": [src_id]
            }),
        )
        .await
        .unwrap();

        // Wait for async turn persistence
        let mut assistant_citations = Vec::new();
        for _ in 0..50 {
            let msgs = store.list_messages_after(&sid, 0).unwrap();
            if let Some(last) = msgs.iter().rfind(|m| m.role == "assistant") {
                assistant_citations = last.citations.clone();
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(assistant_citations.len(), 1);
        assert_eq!(assistant_citations[0].index, 1);
        assert_eq!(assistant_citations[0].page, Some(2));
        assert_eq!(assistant_citations[0].source_title, "Q3-Board.pdf");

        // Strictly ONLY `notebook_retrieve` was declared to the LLM!
        {
            let tool_batches = seen_tools.lock().unwrap();
            assert!(!tool_batches.is_empty());
            for batch in tool_batches.iter() {
                assert_eq!(batch, &vec![NOTEBOOK_RETRIEVE_TOOL.to_string()]);
            }
        }

        // Note upsert + promote to source
        let note_res = rpc::dispatch(
            &state,
            &owner_id,
            methods::NOTEBOOK_NOTE_UPSERT,
            json!({
                "session_id": sid,
                "title": "ARR Takeaway",
                "content_markdown": "Q3 ARR was $48M [1].",
                "citations": assistant_citations
            }),
        )
        .await
        .unwrap();
        let note_id = note_res["note"]["id"].as_str().unwrap().to_string();
        let edit = json!({
            "session_id": sid,
            "note_id": note_id,
            "if_updated_at": note_res["note"]["updated_at"],
            "title": "Q3 ARR",
            "content_markdown": note_res["note"]["content_markdown"],
            "citations": note_res["note"]["citations"]
        });
        let edited = rpc::dispatch(
            &state,
            &owner_id,
            methods::NOTEBOOK_NOTE_UPSERT,
            edit.clone(),
        )
        .await
        .unwrap();
        assert_ne!(edited["note"]["updated_at"], note_res["note"]["updated_at"]);
        let stale = rpc::dispatch(&state, &owner_id, methods::NOTEBOOK_NOTE_UPSERT, edit)
            .await
            .unwrap_err();
        assert_eq!(stale.code, RpcError::conflict("").code);
        let promoted = rpc::dispatch(
            &state,
            &owner_id,
            methods::NOTEBOOK_NOTE_PROMOTE_TO_SOURCE,
            json!({ "session_id": sid, "note_id": note_id }),
        )
        .await
        .unwrap();
        assert_eq!(
            promoted["note"]["promoted_source_id"],
            promoted["source"]["id"]
        );
    }
}

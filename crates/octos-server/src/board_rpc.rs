//! JSON-RPC 2.0 handlers for `board/*` (`board.v1`).
//!
//! Authorizes every `board_id` as a session (`load_session_for_read` for read-only methods,
//! `load_session_for_write` for mutating methods) so cross-tenant users and read-only
//! team reviewer seats cannot read private boards or mutate shared task DAGs.

use std::sync::Arc;

use octos_harness::{BoardError, BoardPost, BoardTask, BoardTaskStatus, ScopeOverlap};
use octos_ui_protocol::{
    BoardPostDto, BoardPostParams, BoardPostResult, BoardReadParams, BoardReadResult,
    BoardScopeOverlapDto, BoardTaskClaimParams, BoardTaskClaimResult, BoardTaskCreateParams,
    BoardTaskCreateResult, BoardTaskDto, BoardTaskListParams, BoardTaskListResult,
    BoardTaskStatusDto, BoardTaskUpdateParams, BoardTaskUpdateResult, RpcError, methods,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::board_bridge::board_handle_for_session;
use crate::rpc::{load_session_for_read, load_session_for_write, parse_params};

fn to_status(s: BoardTaskStatusDto) -> BoardTaskStatus {
    match s {
        BoardTaskStatusDto::Open => BoardTaskStatus::Open,
        BoardTaskStatusDto::InProgress => BoardTaskStatus::InProgress,
        BoardTaskStatusDto::Blocked => BoardTaskStatus::Blocked,
        BoardTaskStatusDto::Completed => BoardTaskStatus::Completed,
        BoardTaskStatusDto::Failed => BoardTaskStatus::Failed,
    }
}

fn from_status(s: BoardTaskStatus) -> BoardTaskStatusDto {
    match s {
        BoardTaskStatus::Open => BoardTaskStatusDto::Open,
        BoardTaskStatus::InProgress => BoardTaskStatusDto::InProgress,
        BoardTaskStatus::Blocked => BoardTaskStatusDto::Blocked,
        BoardTaskStatus::Completed => BoardTaskStatusDto::Completed,
        BoardTaskStatus::Failed => BoardTaskStatusDto::Failed,
    }
}

fn to_post_dto(p: BoardPost) -> BoardPostDto {
    BoardPostDto {
        id: p.id,
        board_id: p.board_id,
        seq: p.seq,
        author: p.author,
        topic: p.topic,
        body: p.body,
        mentions: p.mentions,
        oasp_anchor_id: p.oasp_anchor_id,
        created_at_ms: p.created_at_ms,
    }
}

fn to_task_dto(t: BoardTask) -> BoardTaskDto {
    BoardTaskDto {
        id: t.id,
        board_id: t.board_id,
        title: t.title,
        description: t.description,
        status: from_status(t.status),
        owner: t.owner,
        created_by: t.created_by,
        blocked_by: t.blocked_by,
        write_scopes: t.write_scopes,
        result_summary: t.result_summary,
        revision: t.revision,
        created_at_ms: t.created_at_ms,
        updated_at_ms: t.updated_at_ms,
    }
}

fn to_overlap_dto(w: ScopeOverlap) -> BoardScopeOverlapDto {
    BoardScopeOverlapDto {
        other_task_id: w.other_task_id,
        other_owner: w.other_owner,
        overlapping_scope: w.overlapping_scope,
        other_scope: w.other_scope,
    }
}

fn map_board_err(err: BoardError) -> RpcError {
    match err {
        BoardError::NotFound(m) => RpcError::not_found(m),
        BoardError::RevisionConflict { .. }
        | BoardError::BlockedByDependencies { .. }
        | BoardError::InvalidTransition { .. }
        | BoardError::LimitReached(_) => RpcError::conflict(err.to_string()),
        BoardError::InvalidInput(m) => RpcError::invalid_params(m),
        BoardError::Storage(m) => RpcError::internal(m),
    }
}

pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match method {
        methods::BOARD_POST => {
            let p: BoardPostParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.board_id)?;
            if let Some(aid) = p
                .oasp_anchor_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(oasp) = state.backend.session_oasp_state(&p.board_id)
            {
                crate::oasp_api::verify_anchor_ownership(state, &oasp, Some(aid), None)
                    .await
                    .map_err(crate::oasp_api::ApiError::into_rpc)?;
            }
            let actor = p
                .author
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&identity.user.name);
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id,
                actor,
            );
            let post = board
                .post(&p.topic, &p.body, &p.mentions, p.oasp_anchor_id.as_deref())
                .map_err(map_board_err)?;
            Ok(serde_json::to_value(BoardPostResult {
                post: to_post_dto(post),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::BOARD_READ => {
            let p: BoardReadParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.board_id)?;
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id.clone(),
                &identity.user.name,
            );
            let posts = board
                .read(p.since_seq, p.topic.as_deref(), p.limit.unwrap_or(20))
                .map_err(map_board_err)?;
            let last_seq = posts.last().map_or(p.since_seq, |x| x.seq);
            Ok(serde_json::to_value(BoardReadResult {
                board_id: p.board_id,
                last_seq,
                posts: posts.into_iter().map(to_post_dto).collect(),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::BOARD_TASK_CREATE => {
            let p: BoardTaskCreateParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.board_id)?;
            let actor = p
                .created_by
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&identity.user.name);
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id,
                actor,
            );
            let task = board
                .task_create(&p.title, &p.description, &p.blocked_by, &p.write_scopes)
                .map_err(map_board_err)?;
            Ok(serde_json::to_value(BoardTaskCreateResult {
                task: to_task_dto(task),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::BOARD_TASK_LIST => {
            let p: BoardTaskListParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.board_id)?;
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id.clone(),
                &identity.user.name,
            );
            let tasks = board
                .task_list(p.status.map(to_status), p.owner.as_deref())
                .map_err(map_board_err)?;
            Ok(serde_json::to_value(BoardTaskListResult {
                board_id: p.board_id,
                tasks: tasks.into_iter().map(to_task_dto).collect(),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::BOARD_TASK_CLAIM => {
            let p: BoardTaskClaimParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.board_id)?;
            let actor = p
                .owner
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&identity.user.name);
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id,
                actor,
            );
            let outcome = board
                .task_claim(&p.task_id, p.expected_revision)
                .map_err(map_board_err)?;
            Ok(serde_json::to_value(BoardTaskClaimResult {
                task: to_task_dto(outcome.task),
                scope_warnings: outcome
                    .scope_warnings
                    .into_iter()
                    .map(to_overlap_dto)
                    .collect(),
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::BOARD_TASK_UPDATE => {
            let p: BoardTaskUpdateParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.board_id)?;
            let board = board_handle_for_session(
                state.store.clone(),
                state.hub.clone(),
                state.backend.clone(),
                Arc::downgrade(&state.peers),
                p.board_id,
                &identity.user.name,
            );
            let task = board
                .task_update(
                    &p.task_id,
                    p.expected_revision,
                    to_status(p.status),
                    p.result_summary.as_deref(),
                )
                .map_err(map_board_err)?;
            Ok(serde_json::to_value(BoardTaskUpdateResult {
                task: to_task_dto(task),
            })
            .unwrap_or_else(|_| json!({})))
        }
        _ => Err(RpcError::method_not_found(method)),
    }
}

//! JSON-RPC 2.0 handlers for `oasp/*` (`oasp.control.v1`).

use std::sync::Arc;

use octos_llm::SessionControl as _;
use octos_ui_protocol::{
    OaspAnchorDropParams, OaspAnchorPrefetchParams, OaspAnchorSummaryDto, OaspAnchorsListParams,
    OaspAnchorsListResult, OaspEngineLoadDto, OaspStatusParams, OaspStatusResult, RpcError,
    methods,
};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthIdentity;
use crate::rpc::{load_session_for_read, load_session_for_write, parse_params};

pub async fn dispatch(
    state: &Arc<AppState>,
    identity: &AuthIdentity,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    match method {
        methods::OASP_STATUS => {
            let p: OaspStatusParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let Some(oasp) = state.backend.session_oasp_state(&p.session_id) else {
                return Ok(serde_json::to_value(OaspStatusResult {
                    session_id: p.session_id,
                    active: false,
                    semantic_v1: false,
                    route_label: None,
                    server_ctx_id: None,
                    engine_load: None,
                })
                .unwrap_or_else(|_| json!({})));
            };
            let load = oasp
                .provider
                .engine_load()
                .await
                .ok()
                .flatten()
                .map(|snap| OaspEngineLoadDto {
                    active_slots: snap.active_slots as usize,
                    max_slots: snap.max_slots as usize,
                    waiting_count: snap.waiting_count as usize,
                    prefill_queue_tokens: snap.prefill_queue_tokens,
                    l1_occupancy_pct: snap.l1_occupancy_pct,
                    overload: snap.overload,
                });
            Ok(serde_json::to_value(OaspStatusResult {
                session_id: p.session_id,
                active: true,
                semantic_v1: oasp.provider.supports_semantic_v1(),
                route_label: oasp.route_label,
                server_ctx_id: oasp.server_ctx_id,
                engine_load: load,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::OASP_ANCHORS_LIST => {
            let p: OaspAnchorsListParams = parse_params(params)?;
            let _ = load_session_for_read(state, identity, &p.session_id)?;
            let Some(oasp) = state.backend.session_oasp_state(&p.session_id) else {
                return Ok(serde_json::to_value(OaspAnchorsListResult {
                    session_id: p.session_id,
                    anchors: Vec::new(),
                })
                .unwrap_or_else(|_| json!({})));
            };
            let Some(ctx_id) = oasp.server_ctx_id.as_deref() else {
                return Ok(serde_json::to_value(OaspAnchorsListResult {
                    session_id: p.session_id,
                    anchors: Vec::new(),
                })
                .unwrap_or_else(|_| json!({})));
            };
            let res = oasp
                .provider
                .list_anchors(Some(ctx_id))
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            let anchors = res
                .anchors
                .into_iter()
                .map(|a| OaspAnchorSummaryDto {
                    boundary_id: a.boundary_id,
                    kind: a
                        .kind
                        .and_then(|k| serde_json::to_value(k).ok())
                        .and_then(|v| v.as_str().map(ToOwned::to_owned)),
                    tier: a
                        .tier
                        .and_then(|t| serde_json::to_value(t).ok())
                        .and_then(|v| v.as_str().map(ToOwned::to_owned)),
                    token_count: Some(a.token_pos),
                    pinned: a.has_state,
                })
                .collect();
            Ok(serde_json::to_value(OaspAnchorsListResult {
                session_id: p.session_id,
                anchors,
            })
            .unwrap_or_else(|_| json!({})))
        }
        methods::OASP_ANCHOR_PREFETCH => {
            let p: OaspAnchorPrefetchParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let boundary_id = p.boundary_id.trim();
            if boundary_id.is_empty() {
                return Err(RpcError::invalid_params("boundary_id is required"));
            }
            let Some(oasp) = state.backend.session_oasp_state(&p.session_id) else {
                return Err(RpcError::not_found(format!(
                    "no active OASP context for session `{}`",
                    p.session_id
                )));
            };
            crate::oasp_api::verify_anchor_ownership(state, &oasp, Some(boundary_id), None)
                .await
                .map_err(crate::oasp_api::ApiError::into_rpc)?;
            octos_llm::SessionControl::prefetch_anchor(oasp.provider.as_ref(), boundary_id)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(json!({ "ok": true, "boundary_id": boundary_id }))
        }
        methods::OASP_ANCHOR_DROP => {
            let p: OaspAnchorDropParams = parse_params(params)?;
            let _ = load_session_for_write(state, identity, &p.session_id)?;
            let boundary_id = p.boundary_id.trim();
            if boundary_id.is_empty() {
                return Err(RpcError::invalid_params("boundary_id is required"));
            }
            let Some(oasp) = state.backend.session_oasp_state(&p.session_id) else {
                return Err(RpcError::not_found(format!(
                    "no active OASP context for session `{}`",
                    p.session_id
                )));
            };
            crate::oasp_api::verify_anchor_ownership(state, &oasp, Some(boundary_id), None)
                .await
                .map_err(crate::oasp_api::ApiError::into_rpc)?;
            octos_llm::SessionControl::drop_anchor(oasp.provider.as_ref(), boundary_id, p.unpin)
                .await
                .map_err(|e| RpcError::internal(e.to_string()))?;
            Ok(json!({ "ok": true, "boundary_id": boundary_id }))
        }
        _ => Err(RpcError::method_not_found(method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{SessionOaspState, TurnBackend, TurnEvent, TurnHandle, TurnRequest};
    use crate::{AppState, AuthIdentity, ServerConfig};
    use async_trait::async_trait;
    use octos_llm::{HttpProvider, Protocol};
    use octos_store::Store;
    use octos_ui_protocol::{ApprovalDecision, ToolStatusItem, UserRole, methods};
    use std::net::SocketAddr;
    use tokio::sync::mpsc;

    struct FakeOaspBackend {
        oasp: SessionOaspState,
    }

    #[async_trait]
    impl TurnBackend for FakeOaspBackend {
        async fn start_turn(
            &self,
            _req: TurnRequest,
            _events: mpsc::Sender<TurnEvent>,
        ) -> eyre::Result<TurnHandle> {
            eyre::bail!("unused")
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _request_id: &str,
            _decision: ApprovalDecision,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn respond_user_question(
            &self,
            _session_id: &str,
            _request_id: &str,
            _answers: Value,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn list_builtin_tools(&self) -> Vec<ToolStatusItem> {
            Vec::new()
        }

        fn session_oasp_state(&self, _session_id: &str) -> Option<SessionOaspState> {
            Some(self.oasp.clone())
        }
    }

    #[tokio::test]
    async fn oasp_rpc_anchor_mutations_reject_unowned_or_missing_context_in_multi_user_mode() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = Arc::new(Store::open(dir.path().join("data")).unwrap());
        let http = HttpProvider::new(
            Protocol::Oasp,
            "ws://127.0.0.1:9/v1/oasp/ws",
            None,
            "test-model",
        )
        .unwrap();
        let provider = http.oasp().cloned().unwrap();
        let backend = Arc::new(FakeOaspBackend {
            oasp: SessionOaspState::new(provider, None),
        });
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let state = AppState::new(
            ServerConfig::new(addr, false, ws.clone()),
            store.clone(),
            backend,
        );

        let user = store
            .create_user("oasp@example.com", "OaspUser", UserRole::User)
            .unwrap();
        let id = AuthIdentity {
            user: user.clone(),
            is_admin_token: false,
            raw_token: None,
        };
        let (sess, _) = store
            .open_or_create_session(
                None,
                &user.id,
                &user.id,
                &ws.display().to_string(),
                None,
                Some("OASP"),
            )
            .unwrap();

        for method in [methods::OASP_ANCHOR_PREFETCH, methods::OASP_ANCHOR_DROP] {
            let err = dispatch(
                &state,
                &id,
                method,
                json!({
                    "session_id": sess.session_id,
                    "boundary_id": "foreign-tenant-anchor",
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.code,
                octos_ui_protocol::rpc_error_codes::PERMISSION_DENIED,
                "{method} must fail closed when anchor ownership cannot be verified"
            );
        }
    }
}

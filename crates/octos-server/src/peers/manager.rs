//! Unified manager for Octos 3.0 Task Peers and Host-Owned App Peers.
//!
//! Responsibilities:
//! - Persistent peer lifecycle (`prepare`, `fork`, `send_input`, `gather`, `respond`,
//!   `close`, `reopen`, `purge`) backed by `octos_store::Store`.
//! - Optional git worktree isolation for Task Peers (`worktree: true`).
//! - Native OASP lifecycle: `ctx_pin` when idle, `prefetch_anchor` on `@mention` wake,
//!   `create_context(Some(parent))` / `fork_from_anchor` on `peer_fork`, and shared OASP
//!   work groups.
//! - Host-owned app peer enforcement: 256-bit minted host token (constant-time SHA-256),
//!   `binding_conflict` overlap checks, canonical `verify_bound_dir`, ADR 0007 `peer_respond`
//!   refusal, and host-token authenticated request contexts (`peer/context/open|close`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octos_harness::BoardPost;
use octos_llm::SessionControl as _;
use octos_store::Store;
use octos_store::peers::{
    NewPeer, NewPeerContext, PeerContextRecord, PeerKind, PeerRecord, PeerStatus,
};
use octos_store::session::NewMessage;
use octos_ui_protocol::{
    ApprovalDecision, MessageRecord, PendingApproval, PermissionProfile, events,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::backend::{TurnBackend, TurnEvent, TurnHandle, TurnRequest};
use crate::hub::SessionHub;

use super::app_binding::{
    canonicalize_and_prepare_dir, check_binding_conflict, context_memory_namespace,
    contexts_folder, host_token_matches, is_host_owned_peer, mint_host_token, validate_context_id,
    validate_memory_namespace, verify_bound_dir,
};
use super::host_tools::HostToolRouter;
use super::shared_history::{RunningTurnTracker, ShareHistoryParams};
use super::turn_origin::{TurnOrigin, TurnOriginKind, TurnOriginRegistry, label_prompt};
use super::worktree::{create_peer_worktree, remove_peer_worktree};
use super::{context_session_id, peer_session_id, validate_peer_slug};

/// Minimum blocking wait enforced for model-initiated `peer_gather` to prevent busy polling.
pub const MIN_GATHER_WAIT_MS: u64 = 10_000;
pub const MAX_GATHER_WAIT_MS: u64 = 120_000;
const IDLE_PIN_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct PreparePeerRequest {
    pub slug: String,
    pub originator_session_id: String,
    pub owner_user_id: String,
    pub profile_id: String,
    pub cwd: PathBuf,
    pub team_workspace_id: Option<String>,
    pub repo_ceiling: Option<PathBuf>,
    pub kind: PeerKind,
    pub worktree: bool,
    pub memory_namespace: Option<String>,
    pub host_token: Option<String>,
    pub board_id: Option<String>,
    pub group_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub connection_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreparePeerResult {
    pub peer: PeerRecord,
    pub created: bool,
    /// Only populated once when a NEW host-owned app peer is minted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendPeerInputResult {
    pub peer_slug: String,
    pub session_id: String,
    pub delivered: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatherPeerResult {
    pub slug: String,
    pub session_id: String,
    pub kind: PeerKind,
    pub status: PeerStatus,
    pub terminal_generation: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<PendingApproval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenContextRequest {
    pub peer_slug: String,
    pub context_id: String,
    pub host_token: Option<String>,
    pub share_history: Option<ShareHistoryParams>,
    pub read_parent: bool,
    pub initial_permission: Option<String>,
}

/// Server-wide peer coordinator owned by [`crate::AppState`].
pub struct PeerManager {
    store: Arc<Store>,
    backend: Arc<dyn TurnBackend>,
    hub: Arc<SessionHub>,
    pub host_tools: Arc<HostToolRouter>,
    pub turn_origins: Arc<TurnOriginRegistry>,
    pub running_turns: Arc<RunningTurnTracker>,
    state_notify: Arc<Notify>,
    /// Monotonic terminal completion counter per peer slug for deduped `peer_gather`.
    terminal_generations: Mutex<HashMap<String, u64>>,
    /// Active turn handles keyed by peer slug.
    active_handles: Mutex<HashMap<String, TurnHandle>>,
    /// Pending approval cards waiting on `peer_respond`, keyed by peer slug.
    pending_approvals: Mutex<HashMap<String, Vec<PendingApproval>>>,
}

impl PeerManager {
    pub fn new(
        store: Arc<Store>,
        backend: Arc<dyn TurnBackend>,
        hub: Arc<SessionHub>,
    ) -> Arc<Self> {
        let data_dir = store.data_dir().to_path_buf();
        Arc::new(Self {
            store,
            backend,
            hub,
            host_tools: Arc::new(HostToolRouter::new(data_dir)),
            turn_origins: Arc::new(TurnOriginRegistry::default()),
            running_turns: Arc::new(RunningTurnTracker::default()),
            state_notify: Arc::new(Notify::new()),
            terminal_generations: Mutex::new(HashMap::new()),
            active_handles: Mutex::new(HashMap::new()),
            pending_approvals: Mutex::new(HashMap::new()),
        })
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn backend(&self) -> &Arc<dyn TurnBackend> {
        &self.backend
    }

    pub fn hub(&self) -> &Arc<SessionHub> {
        &self.hub
    }

    fn emit_peer_updated(&self, peer: &PeerRecord) {
        self.hub.emit_session_event(
            &peer.originator_session_id,
            None,
            "peer/updated",
            json!({
                "slug": peer.slug,
                "session_id": peer.peer_session_id,
                "kind": peer.kind,
                "status": peer.status,
                "cwd": peer.cwd,
                "board_id": peer.board_id,
                "last_summary": peer.last_summary,
                "last_error": peer.last_error,
            }),
        );
    }

    fn bump_terminal_generation(&self, slug: &str) -> u64 {
        let mut gens = self
            .terminal_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = gens.entry(slug.to_string()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub fn terminal_generation(&self, slug: &str) -> u64 {
        self.terminal_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(slug)
            .copied()
            .unwrap_or(0)
    }

    /// Create or resume a Task Peer or Host-Owned App Peer.
    pub fn prepare_peer(&self, req: PreparePeerRequest) -> Result<PreparePeerResult, String> {
        let slug = validate_peer_slug(&req.slug)?;

        // Resume existing peer if already registered.
        if let Some(existing) = self
            .store
            .get_peer(&slug)
            .map_err(|e| format!("failed to query peer `{slug}`: {e}"))?
        {
            if existing.status == PeerStatus::Purged {
                return Err(format!("peer `{slug}` was purged and cannot be resumed"));
            }
            if existing.owner_user_id != req.owner_user_id {
                return Err(format!("peer `{slug}` belongs to another user"));
            }
            if is_host_owned_peer(&existing) {
                if !host_token_matches(
                    existing.host_token_sha256.as_deref(),
                    req.host_token.as_deref(),
                ) {
                    return Err(format!(
                        "invalid or missing host_token for host-owned peer `{slug}`"
                    ));
                }
                verify_bound_dir(Path::new(&existing.cwd))?;
                if let Some(conn_id) = req.connection_id.as_deref() {
                    self.host_tools
                        .bind_scope_owner(&format!("peer:{slug}"), conn_id);
                }
            }
            let updated = if req.model.is_some() || req.effort.is_some() {
                self.store
                    .update_peer_model(
                        &slug,
                        req.model.as_deref().or(existing.model.as_deref()),
                        req.effort.as_deref().or(existing.effort.as_deref()),
                    )
                    .map_err(|e| e.to_string())?
                    .unwrap_or(existing)
            } else {
                existing
            };
            self.emit_peer_updated(&updated);
            return Ok(PreparePeerResult {
                peer: updated,
                created: false,
                host_token: None,
            });
        }

        // Create new peer.
        let p_session_id = peer_session_id(&req.originator_session_id, &slug);
        octos_store::validate_session_id(&p_session_id).map_err(|e| e.to_string())?;
        let board_id = req
            .board_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&req.originator_session_id)
            .to_string();

        let (
            canonical_cwd,
            worktree_branch,
            parent_repo_root,
            memory_namespace,
            minted_token,
            token_sha,
        ) = match req.kind {
            PeerKind::HostApp => {
                let raw_ns = req
                    .memory_namespace
                    .as_deref()
                    .ok_or_else(|| "host-owned app peer requires `memory_namespace`".to_string())?;
                let ns = validate_memory_namespace(raw_ns)?;
                let canon = canonicalize_and_prepare_dir(&req.cwd)?;
                verify_bound_dir(&canon)?;
                if let Some(conflict) =
                    check_binding_conflict(&self.store, &ns, &canon, Some(&slug))?
                {
                    return Err(conflict);
                }
                let (token, sha) = mint_host_token();
                (canon, None, None, Some(ns), Some(token), Some(sha))
            }
            PeerKind::Task => {
                if req.worktree {
                    let wt = create_peer_worktree(
                        self.store.data_dir(),
                        &req.cwd,
                        req.repo_ceiling.as_deref(),
                        &slug,
                    )?;
                    (
                        wt.worktree_path,
                        Some(wt.branch),
                        Some(wt.parent_repo_root.display().to_string()),
                        None,
                        None,
                        None,
                    )
                } else {
                    let canon = canonicalize_and_prepare_dir(&req.cwd)?;
                    (canon, None, None, None, None, None)
                }
            }
        };

        let cwd_str = canonical_cwd.display().to_string();
        self.store
            .open_or_create_session(
                Some(&p_session_id),
                &req.owner_user_id,
                &req.profile_id,
                &cwd_str,
                req.team_workspace_id.as_deref(),
                Some(&format!("Peer: {slug}")),
            )
            .map_err(|e| format!("failed to create peer session: {e}"))?;

        let record = self
            .store
            .create_peer(&NewPeer {
                slug: &slug,
                originator_session_id: &req.originator_session_id,
                owner_user_id: &req.owner_user_id,
                profile_id: &req.profile_id,
                peer_session_id: &p_session_id,
                kind: req.kind,
                cwd: &cwd_str,
                worktree_branch: worktree_branch.as_deref(),
                parent_repo_root: parent_repo_root.as_deref(),
                memory_namespace: memory_namespace.as_deref(),
                host_token_sha256: token_sha.as_deref(),
                board_id: &board_id,
                group_id: req.group_id.as_deref(),
                model: req.model.as_deref(),
                effort: req.effort.as_deref(),
            })
            .map_err(|e| format!("failed to persist peer `{slug}`: {e}"))?;

        if req.kind == PeerKind::HostApp
            && let Some(conn_id) = req.connection_id.as_deref()
        {
            self.host_tools
                .bind_scope_owner(&format!("peer:{slug}"), conn_id);
        }

        self.emit_peer_updated(&record);
        Ok(PreparePeerResult {
            peer: record,
            created: true,
            host_token: minted_token,
        })
    }

    /// Fork an existing session (or peer) into a new Task Peer, copying transcript messages
    /// and pre-warming OASP `ctx.fork` or `fork_from_anchor` when available.
    #[allow(clippy::too_many_arguments)]
    pub async fn fork_peer(
        &self,
        new_slug: &str,
        source_session_id: &str,
        originator_session_id: &str,
        owner_user_id: &str,
        profile_id: &str,
        cwd: PathBuf,
        team_workspace_id: Option<String>,
        repo_ceiling: Option<PathBuf>,
        worktree: bool,
        anchor_id: Option<&str>,
    ) -> Result<PreparePeerResult, String> {
        let prepared = self.prepare_peer(PreparePeerRequest {
            slug: new_slug.to_string(),
            originator_session_id: originator_session_id.to_string(),
            owner_user_id: owner_user_id.to_string(),
            profile_id: profile_id.to_string(),
            cwd,
            team_workspace_id,
            repo_ceiling,
            kind: PeerKind::Task,
            worktree,
            memory_namespace: None,
            host_token: None,
            board_id: Some(originator_session_id.to_string()),
            group_id: None,
            model: None,
            effort: None,
            connection_id: None,
        })?;
        if !prepared.created {
            return Err(format!("peer `{}` already exists", prepared.peer.slug));
        }

        // Copy strictly active-branch messages into the forked peer's separate transcript.
        if let Ok(messages) = self.store.list_active_branch_messages(source_session_id) {
            for msg in &messages {
                let _ = self.store.append_message_with_citations(NewMessage {
                    session_id: &prepared.peer.peer_session_id,
                    turn_id: msg.turn_id.as_deref(),
                    role: &msg.role,
                    content: &msg.content,
                    reasoning: msg.reasoning.as_deref(),
                    tool_calls: &msg.tool_calls,
                    media: &msg.media,
                    usage: msg.usage.as_ref(),
                    citations: &msg.citations,
                });
            }
        }

        // Proactively warm OASP context / anchor if source session uses OASP (only after
        // verifying the anchor belongs to `source_session_id`'s OASP context).
        if let Some(oasp) = self.backend.session_oasp_state(source_session_id) {
            if let Some(aid) = anchor_id.map(str::trim).filter(|s| !s.is_empty()) {
                if crate::oasp_api::is_anchor_owned_by_session(&oasp, aid)
                    .await
                    .unwrap_or(false)
                {
                    let _ = octos_llm::SessionControl::prefetch_anchor(oasp.provider.as_ref(), aid)
                        .await;
                }
            } else if let Some(server) = oasp.server_ctx_id.as_deref()
                && let Some(parent_ctx) = oasp.provider.logical_context_id(server)
            {
                let _ = octos_llm::SessionControl::prefetch_context(
                    oasp.provider.as_ref(),
                    &parent_ctx,
                )
                .await;
            }
        }

        Ok(prepared)
    }

    /// Send input to a peer:
    /// - For a Host-Owned App Peer: delivers `peer/input` to the owning host connection.
    /// - For a Task Peer: launches an asynchronous peer turn on its persistent session,
    ///   updating status, pinning OASP context on idle, and waking `gather` waiters on terminal.
    pub async fn send_input(
        self: &Arc<Self>,
        slug: &str,
        owner_user_id: &str,
        actor_is_admin: bool,
        text: &str,
        origin: TurnOrigin,
    ) -> Result<SendPeerInputResult, String> {
        self.send_input_with_policy(slug, owner_user_id, actor_is_admin, text, origin, false)
            .await
    }

    /// Closing a running peer leaves the original request visible in its
    /// transcript. Reopening must not submit that abandoned instruction again.
    pub(super) fn task_history(&self, session_id: &str) -> Result<Vec<MessageRecord>, String> {
        let mut history = self
            .store
            .list_active_branch_messages(session_id)
            .map_err(|e| e.to_string())?;
        let answered: HashSet<_> = history
            .iter()
            .filter(|msg| msg.role == "assistant")
            .filter_map(|msg| msg.turn_id.clone())
            .collect();
        history.retain(|msg| {
            msg.role != "user" || msg.turn_id.as_ref().is_none_or(|id| answered.contains(id))
        });
        Ok(history)
    }

    pub async fn send_input_with_policy(
        self: &Arc<Self>,
        slug: &str,
        owner_user_id: &str,
        actor_is_admin: bool,
        text: &str,
        origin: TurnOrigin,
        auto_deny_approvals: bool,
    ) -> Result<SendPeerInputResult, String> {
        let slug = validate_peer_slug(slug)?;
        let prompt = text.trim();
        if prompt.is_empty() {
            return Err("peer input must be non-empty".into());
        }
        // Serialize admission with close, purge and reopen for this peer only.
        let writer = self.hub.session_writer(&format!("peer:{slug}"));
        let _admission = writer.clone().lock_owned().await;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id && !actor_is_admin {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if !actor_is_admin
            && let Some(peer_sess) = self
                .store
                .get_session(&peer.peer_session_id)
                .map_err(|e| e.to_string())?
            && let Some(ref tws_id) = peer_sess.team_workspace_id
        {
            let Some(user) = self
                .store
                .get_user(owner_user_id)
                .map_err(|e| e.to_string())?
            else {
                return Err("forbidden: peer owner account no longer exists".into());
            };
            let actor = octos_store::TeamActor {
                user_id: &user.id,
                created_ms: user.created_at.timestamp_millis(),
            };
            match self
                .store
                .effective_grant_for_user(actor, tws_id)
                .map_err(|e| e.to_string())?
            {
                Some(g) if g.seat.can_write() => {}
                _ => {
                    return Err(format!(
                        "forbidden: no write access to team workspace for peer `{slug}`"
                    ));
                }
            }
        }
        if peer.status == PeerStatus::Closed || peer.status == PeerStatus::Purged {
            return Err(format!(
                "peer `{slug}` is {} and cannot accept input",
                peer.status.as_str()
            ));
        }
        verify_bound_dir(Path::new(&peer.cwd))?;

        // Host-owned app peers deliver system-agent input as `peer/input` to the host.
        if is_host_owned_peer(&peer) {
            self.host_tools.deliver_peer_input(
                &peer.slug,
                &peer.peer_session_id,
                prompt,
                &origin,
            )?;
            return Ok(SendPeerInputResult {
                peer_slug: peer.slug,
                session_id: peer.peer_session_id,
                delivered: "host_notification",
                turn_id: None,
            });
        }

        if peer.status == PeerStatus::Running {
            // If already running, try steering the active turn handle!
            let active = self
                .active_handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&peer.slug)
                .cloned();
            if let Some(handle) = active
                && let Some(pending) = handle.input.get()
                && pending.push(label_prompt(&origin, prompt))
            {
                return Ok(SendPeerInputResult {
                    peer_slug: peer.slug,
                    session_id: peer.peer_session_id,
                    delivered: "steered",
                    turn_id: Some(handle.turn_id),
                });
            }
            return Err(format!("peer `{slug}` is already running a turn"));
        }

        let turn_id = format!("pturn_{}", Uuid::now_v7().simple());
        let labeled_input = label_prompt(&origin, prompt);
        let history = self.task_history(&peer.peer_session_id)?;
        let (llm_route, fallback_routes) = self
            .store
            .list_llm_routes(&peer.profile_id)
            .map(|routes| {
                let primary = routes
                    .iter()
                    .find(|r| r.config.is_default)
                    .or_else(|| routes.first())
                    .cloned();
                let backups: Vec<_> = routes
                    .into_iter()
                    .filter(|r| primary.as_ref().is_none_or(|p| p.config.id != r.config.id))
                    .collect();
                (primary, backups)
            })
            .unwrap_or((None, Vec::new()));

        let permission_profile = self
            .store
            .get_session(&peer.peer_session_id)
            .ok()
            .flatten()
            .or_else(|| {
                self.store
                    .get_session(&peer.originator_session_id)
                    .ok()
                    .flatten()
            })
            .map(|s| s.permission_profile)
            .unwrap_or(PermissionProfile::Sandbox);

        let handle = TurnHandle::new(turn_id.clone());
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(256);

        let req = TurnRequest {
            session_id: peer.peer_session_id.clone(),
            turn_id: turn_id.clone(),
            workspace_root: peer.cwd.clone(),
            input: labeled_input.clone(),
            media: Vec::new(),
            actor_user_id: Some(peer.owner_user_id.clone()),
            actor_is_admin,
            history,
            permission_profile,
            approval_scopes: Vec::new(),
            allow_saved_approval_scopes: true,
            allow_user_questions: false,
            allow_web_tools: true,
            allow_goal_tools: false,
            model: peer.model.clone(),
            effort: peer.effort.clone(),
            llm_route,
            fallback_routes,
            mcp_connectors: Vec::new(),
            notebook: None,
        };

        let Some(running) = self
            .store
            .update_peer_status_if(
                &peer.slug,
                PeerStatus::Idle,
                PeerStatus::Running,
                None,
                Some(None),
            )
            .map_err(|e| e.to_string())?
        else {
            return Err(format!(
                "peer `{}` is no longer idle (closed, purged, or already running)",
                peer.slug
            ));
        };
        if let Err(err) = self.store.append_message_with_citations(NewMessage {
            session_id: &peer.peer_session_id,
            turn_id: Some(&turn_id),
            role: "user",
            content: &labeled_input,
            reasoning: None,
            tool_calls: &[],
            media: &[],
            usage: None,
            citations: &[],
        }) {
            let _ = self.store.update_peer_status_if(
                &peer.slug,
                PeerStatus::Running,
                PeerStatus::Idle,
                None,
                None,
            );
            return Err(err.to_string());
        }

        self.turn_origins
            .record(&peer.peer_session_id, &turn_id, origin);
        self.emit_peer_updated(&running);
        let started_handle = match self.backend.start_turn_with_handle(req, tx, handle).await {
            Ok(h) => h,
            Err(err) => {
                let msg = err.to_string();
                let failed = self
                    .store
                    .update_peer_status_if(
                        &peer.slug,
                        PeerStatus::Running,
                        PeerStatus::Idle,
                        None,
                        Some(Some(&msg)),
                    )
                    .ok()
                    .flatten();
                self.bump_terminal_generation(&peer.slug);
                self.state_notify.notify_waiters();
                if let Some(p) = failed {
                    self.emit_peer_updated(&p);
                }
                return Err(format!("failed to start peer turn: {msg}"));
            }
        };
        self.active_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(peer.slug.clone(), started_handle);

        let mgr = Arc::clone(self);
        let peer_slug = peer.slug.clone();
        let peer_session = peer.peer_session_id.clone();
        let originator_session = peer.originator_session_id.clone();
        let tid = turn_id.clone();
        tokio::spawn(async move {
            let mut final_summary: Option<String> = None;
            let mut final_error: Option<String> = None;
            while let Some(ev) = rx.recv().await {
                let _write = writer.lock().await;
                if !mgr
                    .active_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&peer_slug)
                    .is_some_and(|h| h.turn_id == tid)
                {
                    return;
                }
                match ev {
                    TurnEvent::ToolStarted {
                        tool_call_id,
                        name,
                        arguments,
                    } => {
                        mgr.hub.emit_session_event(
                            &peer_session,
                            Some(&tid),
                            events::TOOL_STARTED,
                            json!({ "tool_call_id": tool_call_id, "name": name, "arguments": arguments }),
                        );
                    }
                    TurnEvent::ToolCompleted {
                        tool_call_id,
                        name,
                        output,
                        is_error,
                    } => {
                        mgr.hub.emit_session_event(
                            &peer_session,
                            Some(&tid),
                            events::TOOL_COMPLETED,
                            json!({ "tool_call_id": tool_call_id, "name": name, "output": output, "is_error": is_error }),
                        );
                    }
                    TurnEvent::ApprovalRequested(approval) => {
                        if auto_deny_approvals {
                            let req_id = approval.request_id.clone();
                            let _ = mgr
                                .backend
                                .respond_approval(&peer_session, &req_id, ApprovalDecision::Deny)
                                .await;
                            mgr.hub.emit_session_event(
                                &peer_session,
                                Some(&tid),
                                events::APPROVAL_DECIDED,
                                json!({
                                    "request_id": req_id,
                                    "decision": ApprovalDecision::Deny,
                                    "reason": "autonomous peer turn denied interactive tool approval",
                                }),
                            );
                        } else {
                            mgr.pending_approvals
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .entry(peer_slug.clone())
                                .or_default()
                                .push(approval.clone());
                            let payload =
                                serde_json::to_value(&approval).unwrap_or_else(|_| json!({}));
                            mgr.hub.emit_session_event(
                                &peer_session,
                                Some(&tid),
                                events::APPROVAL_REQUESTED,
                                payload.clone(),
                            );
                            mgr.hub.emit_session_event(
                                &originator_session,
                                Some(&tid),
                                events::APPROVAL_REQUESTED,
                                payload,
                            );
                            mgr.state_notify.notify_waiters();
                        }
                    }
                    TurnEvent::ApprovalDecided { request_id, .. }
                    | TurnEvent::ApprovalCancelled { request_id } => {
                        if let Some(list) = mgr
                            .pending_approvals
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_mut(&peer_slug)
                        {
                            list.retain(|a| a.request_id != request_id);
                        }
                    }
                    TurnEvent::UserQuestionRequested(question) => {
                        let _ = mgr
                            .backend
                            .respond_user_question(&peer_session, &question.request_id, json!({}))
                            .await;
                    }
                    TurnEvent::Completed {
                        content,
                        reasoning,
                        tool_calls,
                        citations,
                        usage,
                    } => {
                        if mgr
                            .store
                            .append_message_with_citations(NewMessage {
                                session_id: &peer_session,
                                turn_id: Some(&tid),
                                role: "assistant",
                                content: &content,
                                reasoning: reasoning.as_deref(),
                                tool_calls: &tool_calls,
                                media: &[],
                                usage: usage.as_ref(),
                                citations: &citations,
                            })
                            .is_err()
                        {
                            if let Some(usage) = usage.as_ref() {
                                let _ = mgr.store.set_turn_usage(&peer_session, &tid, usage);
                            }
                            final_error = Some(crate::UNSAVED_REPLY_MESSAGE.to_string());
                        } else {
                            final_summary = Some(content);
                        }
                    }
                    TurnEvent::Error {
                        message,
                        tool_calls,
                        usage,
                    } => {
                        let _ = mgr.store.append_message_with_citations(NewMessage {
                            session_id: &peer_session,
                            turn_id: Some(&tid),
                            role: "assistant",
                            content: &format!("[error] {message}"),
                            reasoning: None,
                            tool_calls: &tool_calls,
                            media: &[],
                            usage: usage.as_ref(),
                            citations: &[],
                        });
                        final_error = Some(message);
                    }
                    _ => {}
                }
            }
            let write = writer.lock().await;
            {
                let mut handles = mgr.active_handles.lock().unwrap_or_else(|e| e.into_inner());
                if handles.get(&peer_slug).is_none_or(|h| h.turn_id != tid) {
                    return;
                }
                handles.remove(&peer_slug);
            }
            mgr.pending_approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&peer_slug);
            // Only return a peer to `Idle` (and pin its OASP context) when it is still
            // `Running`. A peer closed or purged while running MUST stay `Closed`/`Purged`
            // and never resurrect to `Idle`.
            let updated = mgr
                .store
                .update_peer_status_if(
                    &peer_slug,
                    PeerStatus::Running,
                    PeerStatus::Idle,
                    final_summary.as_deref().map(Some),
                    Some(final_error.as_deref()),
                )
                .ok()
                .flatten();
            mgr.bump_terminal_generation(&peer_slug);
            mgr.state_notify.notify_waiters();
            if let Some(p) = updated {
                mgr.emit_peer_updated(&p);
                let state = mgr.backend.session_oasp_state(&peer_session);
                drop(write);
                if let Some(oasp) = state
                    && let Some(server) = oasp.server_ctx_id.as_deref()
                    && let Some(ctx_id) = oasp.provider.logical_context_id(server)
                {
                    let _ = oasp.provider.pin_context(&ctx_id, IDLE_PIN_TTL).await;
                }
            }
        });

        Ok(SendPeerInputResult {
            peer_slug: peer.slug,
            session_id: peer.peer_session_id,
            delivered: "started",
            turn_id: Some(turn_id),
        })
    }

    /// Blocking gather across one or more peers, enforcing `min_wait_ms` when `wait = true`
    /// so models cannot busy-poll in tight loops.
    pub async fn gather_peers_with_min_wait(
        &self,
        owner_user_id: &str,
        originator_session_id: Option<&str>,
        slugs: &[String],
        wait: bool,
        requested_wait_ms: u64,
        min_wait_ms: u64,
    ) -> Result<Vec<GatherPeerResult>, String> {
        let collect = || -> Result<Vec<GatherPeerResult>, String> {
            let records = if slugs.is_empty() {
                self.store
                    .list_peers(Some(owner_user_id), originator_session_id, false)
                    .map_err(|e| e.to_string())?
            } else {
                let mut out = Vec::with_capacity(slugs.len());
                for s in slugs {
                    let s = validate_peer_slug(s)?;
                    let rec = self
                        .store
                        .get_peer(&s)
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("peer `{s}` not found"))?;
                    if rec.owner_user_id != owner_user_id {
                        return Err(format!("forbidden: peer `{s}` belongs to another user"));
                    }
                    out.push(rec);
                }
                out
            };
            Ok(records
                .into_iter()
                .map(|r| {
                    let pending = self
                        .pending_approvals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&r.slug)
                        .cloned()
                        .unwrap_or_default();
                    GatherPeerResult {
                        terminal_generation: self.terminal_generation(&r.slug),
                        slug: r.slug,
                        session_id: r.peer_session_id,
                        kind: r.kind,
                        status: r.status,
                        pending_approvals: pending,
                        last_summary: r.last_summary,
                        last_error: r.last_error,
                    }
                })
                .collect())
        };

        let needs_attention =
            |items: &[GatherPeerResult]| items.iter().any(|p| !p.pending_approvals.is_empty());
        let mut snapshot = collect()?;
        if !wait
            || needs_attention(&snapshot)
            || !snapshot.iter().any(|p| p.status == PeerStatus::Running)
        {
            return Ok(snapshot);
        }

        let wait_ms = requested_wait_ms.clamp(min_wait_ms, MAX_GATHER_WAIT_MS);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let notified = self.state_notify.notified();
            let _ = tokio::time::timeout(remaining, notified).await;
            snapshot = collect()?;
            if needs_attention(&snapshot)
                || !snapshot.iter().any(|p| p.status == PeerStatus::Running)
            {
                break;
            }
        }
        Ok(snapshot)
    }

    pub async fn gather_peers(
        &self,
        owner_user_id: &str,
        originator_session_id: Option<&str>,
        slugs: &[String],
        wait: bool,
        requested_wait_ms: u64,
    ) -> Result<Vec<GatherPeerResult>, String> {
        self.gather_peers_with_min_wait(
            owner_user_id,
            originator_session_id,
            slugs,
            wait,
            requested_wait_ms,
            MIN_GATHER_WAIT_MS,
        )
        .await
    }

    /// Answer a pending tool approval on a Task Peer.
    /// STRICTLY REFUSED for host-owned app peers (ADR 0007): only the person in the
    /// app's own UI may approve tool executions on host-owned peers.
    pub async fn respond_peer_approval(
        &self,
        slug: &str,
        owner_user_id: &str,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let slug = validate_peer_slug(slug)?;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if is_host_owned_peer(&peer) {
            return Err(format!(
                "peer_respond is refused for host-owned app peer `{slug}` (approvals belong exclusively to the person in the app UI)"
            ));
        }
        let res = self
            .backend
            .respond_approval(&peer.peer_session_id, request_id, decision)
            .await
            .map_err(|e| e.to_string());
        if res.is_ok()
            && let Some(list) = self
                .pending_approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&slug)
        {
            list.retain(|a| a.request_id != request_id);
        }
        res
    }

    fn cancel_peer_turn(&self, slug: &str) {
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(slug);
        if let Some(handle) = self
            .active_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(slug)
        {
            handle.cancel();
            self.bump_terminal_generation(slug);
        }
    }

    pub async fn close_peer(&self, slug: &str, owner_user_id: &str) -> Result<PeerRecord, String> {
        let slug = validate_peer_slug(slug)?;
        let _write = self
            .hub
            .session_writer(&format!("peer:{slug}"))
            .lock_owned()
            .await;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if peer.status == PeerStatus::Purged {
            return Err(format!("peer `{slug}` was purged"));
        }
        self.cancel_peer_turn(&slug);
        self.backend.close_session(&peer.peer_session_id).await;
        let updated = self
            .store
            .update_peer_status(&slug, PeerStatus::Closed, None, None)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` vanished"))?;
        self.state_notify.notify_waiters();
        self.emit_peer_updated(&updated);
        Ok(updated)
    }

    pub fn reopen_peer(&self, slug: &str, owner_user_id: &str) -> Result<PeerRecord, String> {
        let slug = validate_peer_slug(slug)?;
        let _write = self.hub.try_write_session(&format!("peer:{slug}"))?;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if peer.status == PeerStatus::Purged {
            return Err(format!("peer `{slug}` was purged and cannot be reopened"));
        }
        verify_bound_dir(Path::new(&peer.cwd))?;
        let updated = self
            .store
            .update_peer_status_if(&slug, PeerStatus::Closed, PeerStatus::Idle, None, None)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` must be closed before reopening"))?;
        self.emit_peer_updated(&updated);
        Ok(updated)
    }

    pub async fn purge_peer(
        &self,
        slug: &str,
        owner_user_id: &str,
        host_token: Option<&str>,
    ) -> Result<(), String> {
        let slug = validate_peer_slug(slug)?;
        let _write = self
            .hub
            .session_writer(&format!("peer:{slug}"))
            .lock_owned()
            .await;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if is_host_owned_peer(&peer)
            && !host_token_matches(peer.host_token_sha256.as_deref(), host_token)
        {
            return Err(format!(
                "invalid or missing host_token for purging host-owned peer `{slug}`"
            ));
        }
        self.cancel_peer_turn(&slug);
        self.backend.close_session(&peer.peer_session_id).await;
        if let Some(repo_root) = peer.parent_repo_root.as_deref() {
            remove_peer_worktree(
                self.store.data_dir(),
                Path::new(repo_root),
                Path::new(&peer.cwd),
            );
        }
        self.store.purge_peer(&slug).map_err(|e| e.to_string())?;
        self.state_notify.notify_waiters();
        if let Ok(Some(purged)) = self.store.get_peer(&slug) {
            self.emit_peer_updated(&purged);
        }
        Ok(())
    }

    /// Open a request context (session, NOT a new peer) under a host-owned app peer.
    pub fn open_context(
        &self,
        owner_user_id: &str,
        req: OpenContextRequest,
    ) -> Result<PeerContextRecord, String> {
        let slug = validate_peer_slug(&req.peer_slug)?;
        let context_id = validate_context_id(&req.context_id)?;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if !is_host_owned_peer(&peer) {
            return Err(format!(
                "peer `{slug}` is not a host-owned app peer and cannot open request contexts"
            ));
        }
        if !host_token_matches(peer.host_token_sha256.as_deref(), req.host_token.as_deref()) {
            return Err(format!("invalid or missing host_token for peer `{slug}`"));
        }
        if peer.status == PeerStatus::Closed || peer.status == PeerStatus::Purged {
            return Err(format!("peer `{slug}` is {}", peer.status.as_str()));
        }
        let peer_cwd = PathBuf::from(&peer.cwd);
        verify_bound_dir(&peer_cwd)?;

        if let Some(existing) = self
            .store
            .get_peer_context(&slug, &context_id)
            .map_err(|e| e.to_string())?
        {
            if existing.closed {
                return Err(format!(
                    "request context `{context_id}` of peer `{slug}` is closed and cannot be revived"
                ));
            }
            verify_bound_dir(Path::new(&existing.cwd))?;
            return Ok(existing);
        }

        let peer_ns = peer
            .memory_namespace
            .as_deref()
            .ok_or_else(|| format!("host-owned peer `{slug}` missing memory_namespace"))?;
        let ctx_ns = context_memory_namespace(peer_ns, &context_id);
        let ctx_dir_raw = contexts_folder(&peer_cwd).join(&context_id);
        let ctx_dir = canonicalize_and_prepare_dir(&ctx_dir_raw)?;
        verify_bound_dir(&ctx_dir)?;
        if !ctx_dir.starts_with(contexts_folder(&peer_cwd)) {
            return Err("request context directory escaped peer contexts folder".into());
        }

        let share_json = req
            .share_history
            .as_ref()
            .map(ShareHistoryParams::normalize)
            .transpose()?
            .map(|s| serde_json::to_string(&s).map_err(|e| e.to_string()))
            .transpose()?;
        let session_id = context_session_id(&peer.originator_session_id, &slug, &context_id);
        octos_store::validate_session_id(&session_id).map_err(|e| e.to_string())?;
        let ctx_cwd_str = ctx_dir.display().to_string();

        let inherited_tws = self
            .store
            .get_session(&peer.peer_session_id)
            .ok()
            .flatten()
            .and_then(|s| s.team_workspace_id);

        self.store
            .open_or_create_session(
                Some(&session_id),
                &peer.owner_user_id,
                &peer.profile_id,
                &ctx_cwd_str,
                inherited_tws.as_deref(),
                Some(&format!("Peer Context: {slug}/{context_id}")),
            )
            .map_err(|e| format!("failed to create request context session: {e}"))?;

        self.store
            .create_peer_context(&NewPeerContext {
                peer_slug: &slug,
                context_id: &context_id,
                session_id: &session_id,
                cwd: &ctx_cwd_str,
                memory_namespace: &ctx_ns,
                share_history_json: share_json.as_deref(),
                read_parent: req.read_parent,
                initial_permission: req.initial_permission.as_deref(),
            })
            .map_err(|e| e.to_string())
    }

    pub async fn close_context(
        &self,
        owner_user_id: &str,
        peer_slug: &str,
        context_id: &str,
        host_token: Option<&str>,
    ) -> Result<(), String> {
        let slug = validate_peer_slug(peer_slug)?;
        let context_id = validate_context_id(context_id)?;
        let peer = self
            .store
            .get_peer(&slug)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("peer `{slug}` not found"))?;
        if peer.owner_user_id != owner_user_id {
            return Err(format!("forbidden: peer `{slug}` belongs to another user"));
        }
        if is_host_owned_peer(&peer)
            && !host_token_matches(peer.host_token_sha256.as_deref(), host_token)
        {
            return Err(format!("invalid or missing host_token for peer `{slug}`"));
        }
        let ctx = self
            .store
            .get_peer_context(&slug, &context_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("request context `{context_id}` not found"))?;
        self.backend.close_session(&ctx.session_id).await;
        self.store
            .close_peer_context(&slug, &context_id)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Wake any idle Task Peers attached to `post.board_id` whose slug is `@mentioned`.
    pub async fn wake_mentioned_peers(self: &Arc<Self>, post: &BoardPost) {
        let Ok(peers) = self.store.list_peers_by_board(&post.board_id) else {
            return;
        };
        for peer in peers {
            if peer.kind != PeerKind::Task || peer.status != PeerStatus::Idle {
                continue;
            }
            let slug_lc = peer.slug.to_ascii_lowercase();
            let mentioned = post
                .mentions
                .iter()
                .any(|m| m == &slug_lc || m == &format!("peer:{slug_lc}"));
            if !mentioned {
                continue;
            }
            if let Some(anchor_id) = post.oasp_anchor_id.as_deref()
                && let Some(oasp) = self.backend.session_oasp_state(&peer.peer_session_id)
            {
                let owned_by_peer = crate::oasp_api::is_anchor_owned_by_session(&oasp, anchor_id)
                    .await
                    .unwrap_or(false);
                let owned_by_board = if owned_by_peer {
                    true
                } else if let Some(board_oasp) = self.backend.session_oasp_state(&post.board_id) {
                    crate::oasp_api::is_anchor_owned_by_session(&board_oasp, anchor_id)
                        .await
                        .unwrap_or(false)
                } else {
                    false
                };
                if owned_by_board {
                    let _ = octos_llm::SessionControl::prefetch_anchor(
                        oasp.provider.as_ref(),
                        anchor_id,
                    )
                    .await;
                }
            }
            let msg = format!(
                "[board @mention seq={} topic={} from={}]\n{}{}",
                post.seq,
                post.topic,
                post.author,
                post.body,
                post.oasp_anchor_id
                    .as_deref()
                    .map(|a| format!("\n(oasp_anchor_id: {a})"))
                    .unwrap_or_default()
            );
            let _ = self
                .send_input_with_policy(
                    &peer.slug,
                    &peer.owner_user_id,
                    false,
                    &msg,
                    TurnOrigin {
                        kind: TurnOriginKind::SystemAgent,
                        label: Some(post.author.clone()),
                    },
                    true,
                )
                .await;
        }
    }
}

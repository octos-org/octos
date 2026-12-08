//! External turns (T-0637, `docs/IM_REMOTE_CONTROL.md` §14): the entry an
//! ingress without a socket starts, stops and answers turns through. The IM
//! bridge (T-0653) is its first user; nothing in `octos serve` calls it yet.
//!
//! Every call names a [`BoundChat`]: a profile this server serves and an
//! existing chat of that profile, both checked when the binding is made.
//! Nothing here takes an optional profile, falls back to `_main`, searches
//! other profiles, or opens a session other than the one named. A Code
//! session cannot be bound.
//!
//! The caller chooses each turn's id. [`ExternalTurns::start`] records it on
//! disk before the turn runs, and answers a second start of the same id with
//! what became of the first instead of running it again. After a restart,
//! [`ExternalTurns::reconcile`] reports each recorded turn by its exact id:
//! never started, running, ended, or orphaned by the restart. A record stays
//! until the caller acknowledges the ended turn. The server neither picks nor
//! deduplicates turn ids, so nothing is matched by text or time.
//!
//! Turns run on a [`LedgerConnection`] and are external (UPCR-2026-036):
//! they keep the external tool allowlist, a session-wide approval granted
//! elsewhere does not approve for them, and this entry can interrupt and
//! answer only its own turns and approvals, never recording a scope.

use super::constants::SharedLiveForwarders;
use super::session_turn_service::{
    Refused, SessionTurnService, TurnCaller, TurnRun, TurnRunner, run_admitted_turn,
};
use super::turn_connection::LedgerConnection;
use super::*;
use crate::runtime::chat_workspace;
use sha2::Digest;

pub(crate) use group::AdmittedGroup;
pub(super) use group::configure_group_tools;

/// Where a profile keeps the ids of the external turns it was asked to run.
const JOURNAL_DIR: &str = "external_turns";

/// A profile this server serves, with the data directory its chats live in.
#[derive(Debug, Clone)]
pub(crate) struct BoundProfile {
    id: String,
    data_dir: PathBuf,
}

impl BoundProfile {
    pub(crate) async fn verify(state: &AppState, profile_id: &str) -> Result<Self, RpcError> {
        ensure_known_profile(state, profile_id)?;
        let runtime = ensure_session_profile_runtime(state, Some(profile_id))
            .await?
            .filter(|runtime| runtime.profile_id == profile_id)
            .ok_or_else(|| {
                runtime_unavailable_error(profile_runtime_unavailable_message(state, profile_id))
            })?;
        Ok(Self {
            id: profile_id.to_owned(),
            data_dir: runtime.data_dir.clone(),
        })
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

/// An existing chat of a [`BoundProfile`], named by its own session id.
#[derive(Debug, Clone)]
pub(crate) struct BoundChat {
    profile: BoundProfile,
    session_id: SessionKey,
}

impl BoundChat {
    pub(crate) fn verify(profile: BoundProfile, session_id: SessionKey) -> Result<Self, RpcError> {
        let refuse = |why: &str| {
            Err(
                RpcError::invalid_params(format!("{} cannot be bound: {why}", session_id.0))
                    .with_data(json!({ "kind": "external_turn_session_invalid" })),
            )
        };
        if session_id.profile_id() != Some(profile.id.as_str()) {
            return refuse("it is not named as a session of the bound profile");
        }
        if session_id.topic().is_some() {
            return refuse("it has a topic");
        }
        match chat_workspace::lookup(&profile.data_dir, &session_id) {
            Ok(Some(chat)) if chat.profile_id == profile.id => Ok(Self {
                profile,
                session_id,
            }),
            Ok(Some(_)) => refuse("its chat belongs to another profile"),
            Ok(None) => refuse("it is not a chat; Code sessions cannot be bound"),
            Err(_) => refuse("its chat folder is unusable"),
        }
    }

    pub(super) fn is_current(&self) -> std::io::Result<bool> {
        Ok(
            chat_workspace::lookup(&self.profile.data_dir, &self.session_id)?
                .is_some_and(|chat| chat.profile_id == self.profile.id),
        )
    }

    pub(crate) fn session_id(&self) -> &SessionKey {
        &self.session_id
    }

    pub(crate) fn profile(&self) -> &BoundProfile {
        &self.profile
    }
}

/// What became of a turn, by its exact id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnRecord {
    /// Not being admitted, not running, nothing in the ledger: it never ran.
    NotStarted,
    /// Being admitted or running.
    Running,
    Completed,
    Interrupted,
    Failed,
    /// It started and the server stopped before it ended. Part of its work
    /// may be done, so it is not run again.
    Orphaned,
}

/// The answer to [`ExternalTurns::start`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Started {
    /// The turn was admitted and runs now.
    Now,
    /// A turn with this id already exists; nothing new runs.
    Already,
}

/// The ledger's account of `turn_id` on `session_id`.
fn ledger_record(
    ledger: &UiProtocolLedger,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> Result<TurnRecord, RpcError> {
    let mut record = TurnRecord::NotStarted;
    for event in ledger.snapshot_events_for_turn(session_id, turn_id)? {
        let UiProtocolLedgerEvent::Notification(notification) = event.event else {
            continue;
        };
        record = match notification {
            UiNotification::TurnStarted(started)
                if started.turn_id == *turn_id && record == TurnRecord::NotStarted =>
            {
                TurnRecord::Running
            }
            UiNotification::TurnCompleted(completed) if completed.turn_id == *turn_id => {
                TurnRecord::Completed
            }
            UiNotification::TurnError(error) if error.turn_id == *turn_id => {
                match error.code.as_str() {
                    "interrupted" => TurnRecord::Interrupted,
                    "orphaned_by_restart" => TurnRecord::Orphaned,
                    _ => TurnRecord::Failed,
                }
            }
            _ => continue,
        };
    }
    Ok(record)
}

pub(crate) struct ExternalTurns {
    state: Arc<AppState>,
    ledger: Arc<UiProtocolLedger>,
    contracts: Arc<UiProtocolContractStores>,
    /// Group turns open sessions through a ledger connection with no live
    /// client; one shared registry keeps repeated opens consistent with the
    /// per-connection pattern.
    live_forwarders: SharedLiveForwarders,
    connection: Arc<LedgerConnection>,
    connection_turns: SharedConnectionTurns,
    /// Held from a start's check to its admission, so two starts of one id
    /// cannot both find it unstarted.
    starting: TokioMutex<()>,
}

fn text_turn(session_id: &SessionKey, turn_id: &TurnId, text: String) -> TurnStartParams {
    TurnStartParams {
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
        input: vec![InputItem::Text { text }],
        media: Vec::new(),
        topic: None,
        rewrite_for: None,
        reasoning_effort: None,
        tool_context: None,
        live_video: false,
        origin: None,
    }
}

impl ExternalTurns {
    pub(crate) fn new(
        state: Arc<AppState>,
        ledger: Arc<UiProtocolLedger>,
        contracts: Arc<UiProtocolContractStores>,
    ) -> Self {
        let server_runtime = state.server_runtime().clone();
        Self {
            state,
            ledger,
            contracts,
            live_forwarders: SharedLiveForwarders::default(),
            connection: Arc::new(LedgerConnection::new(server_runtime)),
            connection_turns: Arc::default(),
            starting: TokioMutex::new(()),
        }
    }

    /// What became of `turn_id` in `chat`.
    pub(crate) async fn record(
        &self,
        chat: &BoundChat,
        turn_id: &TurnId,
    ) -> Result<TurnRecord, RpcError> {
        let session_id = &chat.session_id;
        if TurnAdmission::in_progress(self.state.server_runtime(), session_id, turn_id) {
            return Ok(TurnRecord::Running);
        }
        let registered = {
            let registry = self.state.server_runtime().active_turns.clone();
            let registry = registry.lock().await;
            match registry.get(session_id) {
                Some(active) if active.turn_id == *turn_id => {
                    Some(turn_state_to_lifecycle(&*active.state.lock().await))
                }
                _ => None,
            }
        };
        let ledger = ledger_record(&self.ledger, session_id, turn_id)?;
        Ok(match registered {
            // The ledger may have the end before the registry.
            _ if !matches!(ledger, TurnRecord::NotStarted | TurnRecord::Running) => ledger,
            Some(TurnLifecycleState::Active | TurnLifecycleState::Interrupting) => {
                TurnRecord::Running
            }
            // The registry may mark a turn ended before the ledger has its end.
            Some(TurnLifecycleState::Completed) if ledger == TurnRecord::Running => {
                TurnRecord::Completed
            }
            Some(TurnLifecycleState::Interrupted) if ledger == TurnRecord::Running => {
                TurnRecord::Interrupted
            }
            Some(TurnLifecycleState::Errored) if ledger == TurnRecord::Running => {
                TurnRecord::Failed
            }
            // A turn the ledger saw start before a restart is closed with
            // `orphaned_by_restart` when the ledger loads it again.
            _ => ledger,
        })
    }

    /// Run `text` as turn `turn_id` in `chat`, unless a turn with that id
    /// already exists. The id is on disk before the turn can run.
    pub(crate) async fn start(
        &self,
        chat: &BoundChat,
        turn_id: TurnId,
        text: &str,
    ) -> Result<Started, RpcError> {
        let _starting = self.starting.lock().await;
        match self.record(chat, &turn_id).await? {
            TurnRecord::NotStarted => {}
            _ => return Ok(Started::Already),
        }
        // Still a chat now, not only when it was bound: a deleted chat's id
        // would otherwise run as an ordinary session. Its turn checks again
        // when it builds its runtime, for a delete that comes in between.
        let chat = &BoundChat::verify(chat.profile.clone(), chat.session_id.clone())?;
        record_dispatch(&chat.profile.data_dir, &chat.session_id, &turn_id).map_err(|error| {
            RpcError::internal_error(format!("could not record the turn before it runs: {error}"))
        })?;
        let profile = Some(chat.profile.id.as_str());
        let start = SessionTurnService::new(&self.state, &self.ledger)
            .start_turn(
                &self.caller(),
                &self.contracts,
                &self.state.server_runtime().active_turns,
                &self.connection_turns,
                profile,
                profile,
                Self::ui_features(),
                text_turn(&chat.session_id, &turn_id, text.into()),
                None,
            )
            .await;
        match start.outcome {
            Ok(admitted) => {
                #[cfg(any(test, feature = "test-util"))]
                run_test_pause(&turn_id).await;
                admitted.start();
                Ok(Started::Now)
            }
            Err(Refused::Scope(error) | Refused::Error(error)) => {
                // Refused, it never ran: nothing is left to reconcile.
                let _ = std::fs::remove_file(dispatch_path(
                    &chat.profile.data_dir,
                    &chat.session_id,
                    &turn_id,
                ));
                Err(error)
            }
        }
    }

    /// Follow `chat`'s ledger, so a turn started after this call can be
    /// [awaited](Self::ended).
    pub(crate) fn subscribe(
        &self,
        chat: &BoundChat,
    ) -> tokio::sync::broadcast::Receiver<LedgeredUiProtocolEvent> {
        self.ledger.subscribe(&chat.session_id)
    }

    pub(crate) fn reply(
        &self,
        chat: &BoundChat,
        turn_id: &TurnId,
    ) -> Result<Option<String>, RpcError> {
        let thread = turn_id.0.to_string();
        let mut reply = None;
        for event in self
            .ledger
            .snapshot_events_for_turn(&chat.session_id, turn_id)?
        {
            if let UiProtocolLedgerEvent::Notification(UiNotification::EnvelopeV2(envelope)) =
                event.event
            {
                if let PayloadV2::AssistantPersisted { text, .. } = envelope.envelope.payload {
                    if envelope.envelope.thread_id == thread && !text.trim().is_empty() {
                        reply = Some(text);
                    }
                }
            }
        }
        Ok(reply)
    }

    /// The turns `profile` recorded, each with what became of it or why that
    /// cannot be told now. Nothing is forgotten here: the caller
    /// [acknowledges](Self::acknowledge) each ended turn once it has
    /// delivered the result, so a failed read or delivery loses none.
    pub(crate) async fn reconcile(
        &self,
        profile: &BoundProfile,
    ) -> Vec<(SessionKey, TurnId, Result<TurnRecord, RpcError>)> {
        let mut turns = Vec::new();
        for (session_id, turn_id) in recorded_dispatches(&profile.data_dir) {
            let chat = BoundChat {
                profile: profile.clone(),
                session_id,
            };
            let record = self.record(&chat, &turn_id).await;
            turns.push((chat.session_id, turn_id, record));
        }
        turns
    }

    /// Forget a recorded turn whose result the caller has delivered. Only a
    /// turn that has ended can be forgotten.
    pub(crate) async fn acknowledge(
        &self,
        profile: &BoundProfile,
        session_id: &SessionKey,
        turn_id: &TurnId,
    ) -> Result<(), RpcError> {
        let chat = BoundChat {
            profile: profile.clone(),
            session_id: session_id.clone(),
        };
        if let TurnRecord::NotStarted | TurnRecord::Running = self.record(&chat, turn_id).await? {
            return Err(RpcError::invalid_params(format!(
                "turn {} has not ended",
                turn_id.0
            )));
        }
        match std::fs::remove_file(dispatch_path(&profile.data_dir, session_id, turn_id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(
                RpcError::internal_error(format!("could not forget the turn: {error}")),
            ),
            _ => Ok(()),
        }
    }

    /// Interrupt `turn_id` in `chat`, if this entry started it.
    pub(crate) async fn interrupt(
        &self,
        chat: &BoundChat,
        turn_id: TurnId,
    ) -> Result<TurnInterruptResult, RpcError> {
        let params = TurnInterruptParams {
            session_id: chat.session_id.clone(),
            turn_id,
        };
        SessionTurnService::new(&self.state, &self.ledger)
            .interrupt(
                &self.caller(),
                &self.state.server_runtime().active_turns,
                Some(chat.profile.id.as_str()),
                params,
            )
            .await
    }

    pub(super) fn approval_state(
        &self,
        chat: &BoundChat,
        turn: &TurnId,
        id: &ApprovalId,
    ) -> Option<crate::ui_stores::approvals::ApprovalEntryState> {
        self.contracts.approvals.external_state(
            chat.session_id(),
            turn,
            id,
            self.connection.connection_id().0,
        )
    }

    /// Answer an approval of one of this entry's turns in `chat`. The answer
    /// covers this request only; a scope it asks for is dropped.
    pub(crate) async fn respond_approval(
        &self,
        chat: &BoundChat,
        params: octos_ui_protocol::ui_protocol::ApprovalRespondParams,
    ) -> Result<Value, RpcError> {
        if params.session_id != chat.session_id {
            return Err(RpcError::invalid_params(
                "the approval is not in the bound chat",
            ));
        }
        let caller = self.caller();
        let responded = SessionTurnService::new(&self.state, &self.ledger)
            .respond_approval(
                &caller,
                &self.contracts,
                Some(chat.profile.id.as_str()),
                Some(caller.connection_id()),
                params,
            )
            .await
            .map_err(|(Refused::Scope(error) | Refused::Error(error))| error)?;
        responded.audit(&self.state, &self.contracts).await;
        Ok(responded.result)
    }

    /// The ledger consumer uses the server's manifest risk when offering an approval.
    pub(super) fn ui_features() -> ConnectionUiFeatures {
        ConnectionUiFeatures {
            typed_approvals: true,
            ..Default::default()
        }
    }

    fn caller(&self) -> ExternalCaller {
        ExternalCaller(self.connection.clone())
    }
}

mod group {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use octos_bus::im_group_message::GroupMessage;
    use octos_store::im_group_bindings as store;
    use octos_store::notification_outbox::GroupApproval;
    use octos_store::team_audit::TeamAuditInput;
    use octos_ui_protocol::ui_protocol::ImGroupSender;

    use crate::api::{notification_events::owner_key, workspace_registry};

    #[derive(Clone, Debug)]
    pub(in super::super) struct TeamGroupDriver {
        pub team_workspace_id: String,
        pub user_id: String,
        pub account_created_ms: i64,
        pub membership_id: String,
    }

    #[derive(Clone, Copy, Debug)]
    enum TeamGroupDenial {
        TeamDisabled,
        Unmapped,
        ReadOnlySeat,
        Revoked,
    }

    impl TeamGroupDenial {
        fn reply_message(self) -> &'static str {
            match self {
                Self::TeamDisabled => "Team workspaces are not enabled for this workspace.",
                Self::Unmapped => {
                    "Your group account is not linked to an active team member for this workspace."
                }
                Self::ReadOnlySeat => {
                    "Read-only reviewer seat cannot drive tasks in this team workspace."
                }
                Self::Revoked => "You no longer have access to this team workspace.",
            }
        }
    }

    fn resolve_team_group_driver(
        state: &AppState,
        root: &Path,
        binding: &store::Binding,
        sender_id: &str,
    ) -> Result<Option<(AuthIdentity, TeamGroupDriver)>, TeamGroupDenial> {
        let Some(team) = state.team_workspaces.as_ref() else {
            if crate::api::team_scope::is_reserved_team_data_dir(state, &root.to_string_lossy()) {
                return Err(TeamGroupDenial::TeamDisabled);
            }
            return Ok(None);
        };
        let Some(team_ws_id) = team.store().workspace_for_path(root) else {
            return Ok(None);
        };
        let deny = |actor: &str, member: Option<&str>, reason: &str, err: TeamGroupDenial| {
            team.audit(TeamAuditInput::denied(
                actor,
                member,
                Some(&team_ws_id),
                "im.group.drive",
                Some(&team_ws_id),
                reason,
            ));
            Err(err)
        };
        let Some(user_id) = binding.member_users.get(sender_id) else {
            return deny(
                sender_id,
                None,
                "team_access_revoked",
                TeamGroupDenial::Unmapped,
            );
        };
        let Some(user) = state
            .user_store
            .as_ref()
            .and_then(|users| users.get(user_id).ok().flatten())
        else {
            return deny(
                user_id,
                None,
                "team_access_revoked",
                TeamGroupDenial::Revoked,
            );
        };
        let created_ms = user.created_at.timestamp_millis();
        let Ok(Some(grant)) = team
            .store()
            .resolve_grant(&user.id, created_ms, &team_ws_id)
        else {
            return deny(
                &user.id,
                None,
                "team_access_revoked",
                TeamGroupDenial::Revoked,
            );
        };
        if !grant.seat.can_write() {
            return deny(
                &user.id,
                Some(&grant.membership_id),
                "team_seat_read_only",
                TeamGroupDenial::ReadOnlySeat,
            );
        }
        team.audit(TeamAuditInput::allowed(
            &user.id,
            Some(&grant.membership_id),
            Some(&team_ws_id),
            "im.group.drive",
            Some(&team_ws_id),
        ));
        let identity = AuthIdentity::User {
            id: user.id.clone(),
            role: user.role,
            account_created_at: Some(user.created_at),
        };
        let driver = TeamGroupDriver {
            team_workspace_id: team_ws_id,
            user_id: user.id,
            account_created_ms: created_ms,
            membership_id: grant.membership_id,
        };
        Ok(Some((identity, driver)))
    }

    pub(crate) struct AdmittedGroup {
        approval: GroupApproval,
        workspace: store::Workspace,
        root: PathBuf,
        private_sender: String,
        pub(in super::super) driver: AuthIdentity,
        pub(in super::super) team_driver: Option<TeamGroupDriver>,
    }

    impl AdmittedGroup {
        pub(in super::super) fn approval(&self) -> GroupApproval {
            self.approval.clone()
        }

        pub(in super::super) fn root(&self) -> &Path {
            &self.root
        }

        pub(in super::super) fn sender(&self) -> ImGroupSender {
            let claim = &self.approval.claim;
            ImGroupSender {
                binding_id: claim.binding_id,
                binding_revision: claim.revision,
                platform: self.approval.group.installation.platform,
                sender_id: claim.sender_id.clone(),
                message_id: claim.message_id.clone(),
                display_label: None,
            }
        }

        pub(in super::super) async fn current(
            &self,
            state: &AppState,
            ledger: &UiProtocolLedger,
        ) -> bool {
            let Ok(bindings) = ledger.group_bindings().await else {
                return false;
            };
            let GroupApproval { group, claim, .. } = &self.approval;
            let binding_ok = matches!(
                bindings.current(group, claim),
                Ok(Some(binding)) if binding.workspace == self.workspace
            ) && workspace_root(state, &self.workspace)
                .is_ok_and(|path| path == self.root);
            if !binding_ok {
                return false;
            }
            if let Some(td) = &self.team_driver {
                let Some(team) = state.team_workspaces.as_ref() else {
                    return false;
                };
                return team
                    .store()
                    .resolve_grant(&td.user_id, td.account_created_ms, &td.team_workspace_id)
                    .ok()
                    .flatten()
                    .is_some_and(|grant| {
                        grant.membership_id == td.membership_id && grant.seat.can_write()
                    });
            }
            true
        }
    }

    type InlineApproval = Arc<
        dyn Fn(
                octos_agent::approval::PendingApprovalDraft,
            ) -> futures::future::BoxFuture<'static, bool>
            + Send
            + Sync,
    >;

    pub(in super::super) fn configure_group_tools(
        requester: &Arc<UiProtocolApprovalRequester>,
        registry: &mut octos_agent::ToolRegistry,
    ) -> Option<InlineApproval> {
        let group = requester.ws.group()?;
        let admission = requester.clone();
        registry.set_workspace_write_authorization(Arc::new(move || {
            let admission = admission.clone();
            Box::pin(async move {
                let permit = admission.ledger.group_admission.clone().lock_owned().await;
                let group = admission.ws.group().expect("group tool configuration");
                eyre::ensure!(
                    group.current(&admission.state, &admission.ledger).await,
                    "The workspace group binding no longer allows this write"
                );
                Ok(permit)
            })
        }));
        let owner = group.workspace.profile.clone();
        let driver = group.team_driver.as_ref().map(|td| td.user_id.clone());
        let sender = group.private_sender.clone();
        let requester = requester.clone();
        Some(Arc::new(move |draft| {
            let requester = requester.clone();
            let authorized =
                draft.request.authorized_approvers.iter().any(|id| {
                    id == &owner || id == &sender || driver.as_deref() == Some(id.as_str())
                });
            Box::pin(async move {
                if !authorized {
                    return false;
                }
                let Ok(timeout) = (draft.request.expires_at - Utc::now()).to_std() else {
                    return false;
                };
                let request = ToolApprovalRequest {
                    tool_id: draft.tool_id,
                    tool_name: draft.request.tool_name,
                    title: draft.request.title,
                    body: draft.request.summary,
                    cwd: None,
                    command: None,
                    once_only: true,
                    host_tool: None,
                };
                tokio::time::timeout(
                    timeout,
                    octos_agent::ToolApprovalRequester::request_approval(&*requester, request),
                )
                .await
                .is_ok_and(|decision| decision == ToolApprovalDecision::Approve)
            })
        }))
    }

    fn workspace_root(state: &AppState, workspace: &store::Workspace) -> eyre::Result<PathBuf> {
        eyre::ensure!(
            owner_key(state, &workspace.profile)? == workspace.owner,
            "IM workspace owner changed"
        );
        let root =
            workspace_registry::get_workspace(state, &workspace.profile, &workspace.workspace_id)
                .map_err(|e| eyre::eyre!(e.message))?;
        eyre::ensure!(
            root.available && root.writable && !root.archived,
            "IM workspace unavailable"
        );
        Ok(PathBuf::from(root.canonical_path))
    }

    fn session_id(profile: &str, claim: &store::Claim, topic: Option<&str>) -> SessionKey {
        let topic = topic.map_or_else(String::new, |topic| URL_SAFE_NO_PAD.encode(topic));
        SessionKey(format!(
            "{profile}:api:im-group-{}-{topic}",
            claim.binding_id
        ))
    }

    impl ExternalTurns {
        pub(in super::super) async fn receive_group<F>(
            &self,
            installation: store::Installation,
            message: GroupMessage,
            reply: impl FnOnce(String) -> F + Send + 'static,
        ) -> eyre::Result<()>
        where
            F: Future<Output = eyre::Result<()>> + Send + 'static,
        {
            if self.state.host_managed.is_some() {
                return Ok(());
            }
            if message.text.starts_with("/octos-pair ") {
                return super::super::group_bindings::handle_pairing(
                    &self.ledger,
                    installation,
                    message,
                )
                .await;
            }
            let group = store::Group {
                installation,
                id: message.group_id,
            };
            let bindings = self.ledger.group_bindings().await?;
            let claim = match bindings.claim(&store::Message {
                group: &group,
                id: &message.message_id,
                sender_id: &message.sender_id,
                sent_at: message.sent_at,
            })? {
                store::Decision::Ignore => return Ok(()),
                store::Decision::Deny => {
                    let reason = bindings
                        .binding(&group)
                        .ok()
                        .flatten()
                        .and_then(|binding| {
                            let root = workspace_root(&self.state, &binding.workspace).ok()?;
                            resolve_team_group_driver(
                                &self.state,
                                &root,
                                &binding,
                                &message.sender_id,
                            )
                            .err()
                            .map(TeamGroupDenial::reply_message)
                        })
                        .unwrap_or("You cannot start work in this group.");
                    return reply(reason.into()).await;
                }
                store::Decision::Admit(claim) | store::Decision::Replay(claim) => claim,
            };
            let Some(binding) = bindings.current(&group, &claim)? else {
                return Ok(());
            };
            let profile = binding.workspace.profile.as_str();
            let session = session_id(profile, &claim, message.topic_id.as_deref());
            let turn = TurnId(claim.turn_id);
            let root = workspace_root(&self.state, &binding.workspace)?;
            let team_resolved =
                match resolve_team_group_driver(&self.state, &root, &binding, &claim.sender_id) {
                    Ok(resolved) => resolved,
                    Err(denial) => {
                        return reply(denial.reply_message().into()).await;
                    }
                };
            let cwd = root
                .to_str()
                .ok_or_else(|| eyre::eyre!("IM workspace path is not UTF-8"))?;
            let owner = match &self.state.user_store {
                Some(users) => users.get(profile)?,
                None => None,
            }
            .map_or(AuthIdentity::Admin, |user| AuthIdentity::User {
                id: user.id,
                role: user.role,
                account_created_at: Some(user.created_at),
            });
            let (driver, team_driver) = match team_resolved {
                Some((identity, td)) => (identity, Some(td)),
                None => (owner, None),
            };
            let team_driver_watch = team_driver.clone();
            let mut connection = LedgerConnection::new(self.state.server_runtime().clone());
            let group = AdmittedGroup {
                approval: GroupApproval {
                    group,
                    claim,
                    destination_id: binding.destination.id,
                },
                workspace: binding.workspace.clone(),
                root: root.clone(),
                private_sender: binding.destination.sender_id,
                driver,
                team_driver,
            };
            let features = ConnectionUiFeatures {
                session_workspace_cwd: true,
                session_work_mode_v1: true,
                workspace_session_refs_v1: true,
                ..Self::ui_features()
            };
            let opened = open_session_result_with_mode(
                &self.state,
                &self.ledger,
                &self.live_forwarders,
                &self.contracts.approvals,
                &self.contracts.user_questions,
                connection.connection_id(),
                Some(profile),
                Some(profile),
                features,
                SessionOpenParams {
                    session_id: session.clone(),
                    cwd: Some(cwd.into()),
                    work_mode: Some(WorkMode::Code),
                    ..Default::default()
                },
                false,
            )
            .await
            .map_err(|e| eyre::eyre!(e.message))?;
            let link = opened
                .result
                .session_ref
                .as_deref()
                .and_then(|reference| self.ledger.notifications.link("session_ref", reference));

            let active = self.state.server_runtime().active_turns.clone();
            let mut revocations = self
                .state
                .team_workspaces
                .as_ref()
                .filter(|_| team_driver_watch.is_some())
                .map(|team| team.subscribe_revocations());
            let guard = self.ledger.group_admission.lock().await;
            if !group.current(&self.state, &self.ledger).await
                || active
                    .lock()
                    .await
                    .get(&session)
                    .is_some_and(|entry| entry.turn_id == turn)
                || ledger_record(&self.ledger, &session, &turn)
                    .map_err(|e| eyre::eyre!(e.message))?
                    != TurnRecord::NotStarted
            {
                return Ok(());
            }
            connection.group = Some(group);
            let connection = Arc::new(connection);
            let mut events = self.ledger.subscribe(&session);
            let start = SessionTurnService::new(&self.state, &self.ledger)
                .start_turn(
                    &ExternalCaller(connection.clone()),
                    &self.contracts,
                    &active,
                    &self.connection_turns,
                    Some(profile),
                    Some(profile),
                    features,
                    text_turn(&session, &turn, message.text),
                    None,
                )
                .await;
            let admitted = start
                .outcome
                .map_err(|(Refused::Scope(e) | Refused::Error(e))| eyre::eyre!(e.message))?;
            admitted.start();
            drop(guard);
            let ledger = self.ledger.clone();
            let state = self.state.clone();
            let connection_turns = self.connection_turns.clone();
            let contracts = self.contracts.clone();
            let active_turns = active.clone();
            tokio::spawn(async move {
                loop {
                    let rev_fut = async {
                        match revocations.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        ev = events.recv() => {
                            if matches!(ev, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                                break;
                            }
                            let text = match ledger_record(&ledger, &session, &turn) {
                                Ok(TurnRecord::NotStarted | TurnRecord::Running) => continue,
                                Ok(TurnRecord::Completed) => {
                                    "Group request finished. Open Octos to view its result."
                                }
                                Ok(_) => "Group request did not complete. Open Octos to view its status.",
                                Err(_) => break,
                            };
                            if let Some(group) = connection.group()
                                && group.current(&state, &ledger).await
                                && let Err(error) = reply(match &link {
                                    Some(link) => format!("{text}\n{link}"),
                                    None => text.into(),
                                })
                                .await
                            {
                                tracing::warn!(%error, "IM group reply failed");
                            }
                            break;
                        }
                        rev = rev_fut => {
                            let should_check = match rev {
                                Ok(ev) => team_driver_watch.as_ref().is_some_and(|td| {
                                    ev.user_id == td.user_id
                                        && ev
                                            .workspace_id
                                            .as_deref()
                                            .is_none_or(|ws| ws == td.team_workspace_id)
                                }),
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    revocations = None;
                                    false
                                }
                            };
                            if should_check {
                                let still_valid = match connection.group() {
                                    Some(g) => g.current(&state, &ledger).await,
                                    None => false,
                                };
                                if !still_valid {
                                    let registered = {
                                        let mut turns = connection_turns.lock().await;
                                        match turns.get(&session) {
                                            Some(reg) if reg.turn_id == turn => turns.remove(&session),
                                            _ => None,
                                        }
                                    };
                                    if let Some(registered) = registered {
                                        abort_single_turn(
                                            &session,
                                            &registered,
                                            &active_turns,
                                            &contracts.scopes,
                                            &ledger,
                                            &contracts.approvals,
                                            &contracts.user_questions,
                                            InterruptOrigin::IngressRevoked,
                                            "team_access_revoked",
                                            "Team workspace grant was revoked or downgraded; running group turn cancelled.",
                                            None,
                                        )
                                        .await;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            Ok(())
        }
    }
}

/// Tests pause an admitted turn here, before it runs, under the key
/// `<turn id>/run` of [`TURN_ADMISSION_TEST_PAUSES`].
#[cfg(any(test, feature = "test-util"))]
async fn run_test_pause(turn_id: &TurnId) {
    let pause = TURN_ADMISSION_TEST_PAUSES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&format!("{}/run", turn_id.0));
    if let Some((reached, release)) = pause {
        reached.notify_one();
        release.notified().await;
    }
}

/// Record `turn_id` of `session_id` before it runs: written whole, synced,
/// then renamed into place.
fn record_dispatch(
    data_dir: &Path,
    session_id: &SessionKey,
    turn_id: &TurnId,
) -> std::io::Result<()> {
    use std::io::Write;
    let dir = data_dir.join(JOURNAL_DIR);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    let path = dispatch_path(data_dir, session_id, turn_id);
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let record = serde_json::to_vec(&json!({ "session_id": session_id, "turn_id": turn_id }))?;
    let written = (|| {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&record)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Where `turn_id` of `session_id` is recorded. A turn id names a turn within
/// its session only.
fn dispatch_path(data_dir: &Path, session_id: &SessionKey, turn_id: &TurnId) -> PathBuf {
    let session = format!("{:x}", sha2::Sha256::digest(session_id.0.as_bytes()));
    data_dir
        .join(JOURNAL_DIR)
        .join(format!("{}-{}.json", &session[..16], turn_id.0))
}

/// Every turn recorded under `data_dir`. A record that cannot be read is
/// skipped.
fn recorded_dispatches(data_dir: &Path) -> Vec<(SessionKey, TurnId)> {
    #[derive(Deserialize)]
    struct Dispatch {
        session_id: SessionKey,
        turn_id: TurnId,
    }
    let Ok(entries) = std::fs::read_dir(data_dir.join(JOURNAL_DIR)) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| {
            let dispatch: Dispatch = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            Some((dispatch.session_id, dispatch.turn_id))
        })
        .collect()
}

/// The caller of this entry's turns: external, on its ledger connection.
struct ExternalCaller(Arc<LedgerConnection>);

impl TurnCaller for ExternalCaller {
    type Runner = ExternalRunner;

    fn connection_id(&self) -> ConnectionId {
        self.0.connection_id()
    }

    fn is_external(&self) -> bool {
        self.0.is_external()
    }

    fn ingress_generation(&self) -> Option<u64> {
        None
    }

    fn emit_durable(
        &self,
        ledger: &UiProtocolLedger,
        notification: UiNotification,
    ) -> Result<(), SendError> {
        send_notification_durable(&*self.0, ledger, notification)
    }

    fn turn_runner(&self) -> ExternalRunner {
        ExternalRunner(self.0.clone())
    }
}

/// Runs this entry's turns on its ledger connection.
struct ExternalRunner(Arc<LedgerConnection>);

impl TurnRunner for ExternalRunner {
    async fn run(self, run: TurnRun) {
        run_admitted_turn(self.0, run).await;
    }
}

#[cfg(any(test, feature = "test-util"))]
#[path = "ui_protocol_external_turns_tests.rs"]
pub(super) mod tests;

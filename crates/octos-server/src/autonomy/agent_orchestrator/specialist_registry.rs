//! Native/CLI specialist registry, background-task upsert, status/output/artifacts, and agent restore.

use super::*;

impl InProcessAgentOrchestrator {
    #[cfg(any(test, feature = "transport-test-fixtures"))]
    pub(crate) fn upsert_agent(&self, upsert: AgentUpsert) -> Result<Value, RpcError> {
        let scope = WorkspaceScope::from_raw(upsert.cwd.as_deref());
        self.upsert_agent_scoped(upsert, scope)
    }

    pub(crate) fn upsert_agent_scoped(
        &self,
        upsert: AgentUpsert,
        workspace_scope: Option<WorkspaceScope>,
    ) -> Result<Value, RpcError> {
        let now = now_ms();
        let mut state = self.state();
        let previous = state.agents.get(&upsert.agent_id);
        let previous_status = previous.map(|agent| agent.status.clone());
        let existing = previous.is_some();
        // Stage a complete candidate without publishing any live admission.
        let mut agent = previous.cloned().unwrap_or_else(|| AutonomyAgentRecord {
            agent_id: upsert.agent_id.clone(),
            parent_agent_id: upsert.parent_agent_id.clone(),
            session_id: upsert.session_id.clone(),
            task_id: upsert.task_id.clone(),
            path: upsert.path.clone(),
            role: upsert.role.clone(),
            nickname: upsert.nickname.clone(),
            backend_kind: upsert.backend_kind.clone(),
            status: upsert.status.clone(),
            last_task: upsert.last_task.clone(),
            cwd: upsert.cwd.clone(),
            workspace_scope: workspace_scope.clone(),
            profile_id: upsert.profile_id.clone(),
            output: String::new(),
            artifacts: Vec::new(),
            created_at_ms: now,
            updated_at_ms: now,
            context_contract: None,
            restored: false,
        });
        agent.parent_agent_id = upsert.parent_agent_id;
        agent.session_id = upsert.session_id;
        agent.task_id = upsert.task_id;
        agent.path = upsert.path;
        agent.role = upsert.role;
        agent.nickname = upsert.nickname;
        agent.backend_kind = upsert.backend_kind;
        agent.status = upsert.status;
        agent.last_task = upsert.last_task;
        agent.cwd = upsert.cwd;
        agent.workspace_scope = workspace_scope;
        agent.profile_id = upsert.profile_id;
        agent.updated_at_ms = now;
        agent.restored = false;

        let cwd_hash = scatter_scope_hash(agent.workspace_scope.as_ref());
        let cohort_key = scatter_cohort_key(&agent_continuation_group_id(&agent), cwd_hash);
        // Peers do not expand ordinary spawn cohorts, even after a join.
        let cohort = (!existing && agent.backend_kind != PEER_HANDOFF_BACKEND_KIND)
            .then(|| state.scatter_join_state.get(&cohort_key))
            .flatten()
            .filter(|join| join.last_joined_key.is_some())
            .map(|join| CohortEpochAdmission {
                cwd_hash,
                epoch: join.join_epoch.saturating_add(1),
            });
        persist_agent_admission(&state, &agent, cohort.clone())
            .map_err(|error| agent_persist_error(&agent, error))?;
        state.admitted_agent_ids.insert(agent.agent_id.clone());
        if let Some(cohort) = cohort {
            let join = state.scatter_join_state.entry(cohort_key).or_default();
            join.join_epoch = join.join_epoch.max(cohort.epoch);
        }
        let transitioned_terminal = is_agent_terminal_status(&agent.status)
            && previous_status
                .as_deref()
                .is_none_or(|status| !is_agent_terminal_status(status) || status != agent.status);
        let payload = autonomy_agent_json(&agent);
        state.agents.insert(agent.agent_id.clone(), agent.clone());
        // A failed carrier read defers notification after the live status
        // already changed. Same-status re-forwards must retry that undelivered
        // verdict, while a matching delivered mark keeps normal dedupe intact.
        let terminal_delivery_pending = is_agent_terminal_status(&agent.status)
            && state
                .delivered_child_marks
                .get(&child_completed_dedupe_key(
                    &agent_continuation_group_id(&agent),
                    &agent.session_id.0,
                    &agent.agent_id,
                ))
                .is_none_or(|mark| mark.status != agent.status);
        if transitioned_terminal || terminal_delivery_pending {
            enqueue_agent_terminal_continuations(&mut state, &agent);
        }
        Ok(payload)
    }

    pub(crate) async fn run_native_specialist(
        &self,
        request: NativeSpecialistLaunchRequest,
    ) -> Result<NativeSpecialistRunResult, RpcError> {
        let NativeSpecialistLaunchRequest {
            agent_id,
            parent_agent_id,
            session_id,
            profile_id,
            role,
            nickname,
            task,
            cwd,
            llm,
            memory,
            tools,
            system_prompt,
            agent_config,
            task_ledger_path,
            event_tx,
            dispatch_policy,
        } = request;

        let agent_id = agent_id.unwrap_or_else(|| format!("native-{}", uuid::Uuid::now_v7()));
        let path = format!(
            "{}/{}",
            parent_agent_id.as_deref().unwrap_or("master"),
            agent_id
        );
        if let Some(policy) = dispatch_policy.as_ref() {
            let backend = octos_agent::DispatchBackendMetadata::sandboxed(
                NATIVE_SPECIALIST_BACKEND_KIND,
                cwd.to_string_lossy().into_owned(),
            );
            let task_payload = json!({
                "task": task.as_str(),
                "cwd": cwd.to_string_lossy().into_owned(),
            });
            if let Err(denial) = octos_agent::enforce_dispatch_gates_for_backend(
                policy.as_ref(),
                &backend,
                octos_agent::DispatchTarget {
                    dispatch_id: &agent_id,
                    tool_name: NATIVE_SPECIALIST_BACKEND_KIND,
                    task: &task_payload,
                },
            )
            .await
            {
                return Err(autonomy_error(
                    kinds::AGENT_CONTROL_FORBIDDEN,
                    format!(
                        "dispatch rejected by policy ({}): {}",
                        denial.last_dispatch_outcome, denial.reason
                    ),
                    Some(&session_id),
                    Some(&profile_id),
                    Some(("agent_id", agent_id.as_str())),
                ));
            }
        }
        // #1127 codex P2 follow-up to #991 / M15-B: arm the
        // cancellation handle BEFORE we publish the agent as `running`
        // and emit the AGENT_UPDATED event. A client that sees the
        // running event and immediately calls `interrupt_agent` /
        // `close_agent` must hit a registered token. With the prior
        // ordering (register after publish + after worker construction)
        // the notification was lost and the worker ran to completion
        // even though the agent's terminal status had been stamped.
        let cancel_token = self.register_agent_cancellation(&agent_id);

        let workspace_scope = WorkspaceScope::from_path(&cwd);
        let initial_agent = match self.upsert_agent_scoped(
            AgentUpsert {
                agent_id: agent_id.clone(),
                parent_agent_id: parent_agent_id.clone(),
                session_id: session_id.clone(),
                task_id: None,
                path,
                role: role.clone(),
                nickname: nickname.clone(),
                backend_kind: NATIVE_SPECIALIST_BACKEND_KIND.to_owned(),
                status: "running".to_owned(),
                last_task: Some(task.clone()),
                cwd: Some(cwd.to_string_lossy().into_owned()),
                profile_id: profile_id.clone(),
            },
            workspace_scope,
        ) {
            Ok(agent) => agent,
            Err(error) => {
                self.deregister_agent_cancellation(&agent_id);
                return Err(error);
            }
        };
        let supervisor = tools.supervisor();
        let raw_task_id = supervisor.register_with_lineage(
            "native_agent",
            &agent_id,
            Some(&session_id.to_string()),
            task_ledger_path.as_deref().and_then(Path::to_str),
        );
        let task_id = raw_task_id
            .parse::<TaskId>()
            .ok()
            .filter(|_| !raw_task_id.is_empty());
        if !raw_task_id.is_empty() {
            let template = RoleTemplate::for_name(&role);
            let runtime_policy_stamp = template
                .map(|template| {
                    template.runtime_policy_stamp(
                        "supervisor",
                        NATIVE_SPECIALIST_BACKEND_KIND,
                        None,
                    )
                })
                .unwrap_or_else(|| {
                    json!({
                        "template_id": "m14-c.subagent_runtime.v1",
                        "role": role.clone(),
                        "source": "supervisor",
                        "backend": NATIVE_SPECIALIST_BACKEND_KIND,
                        "tool_policy_id": "coding-v1",
                    })
                });
            supervisor.set_m13b_projection(
                &raw_task_id,
                Some("supervisor".to_owned()),
                Some(role.clone()),
                Some(task.chars().take(160).collect()),
                Some(0),
                Some(runtime_policy_stamp),
            );
            supervisor.mark_running(&raw_task_id);
            supervisor.mark_runtime_state(
                &raw_task_id,
                octos_agent::TaskRuntimeState::ExecutingTool,
                Some(
                    json!({
                        "workflow_kind": "native_specialist",
                        "current_phase": "model_run",
                        "progress_message": format!("{nickname} is running"),
                    })
                    .to_string(),
                ),
            );
        }

        if let Some(agent) = self.state().agents.get_mut(&agent_id) {
            agent.task_id = task_id.clone();
        }
        // #1021 / M17-C — native specialists currently run on the parent session's context manager without forking; from the dispatch contract's perspective that is `external_context_unmanaged` with `risk: "medium"`. When the native runner starts forking child contexts via `ContextManager::from_forked_child_context` this should switch to `managed_payload(context_ref)` with `risk: "low"` (see #1022).
        let native_contract = DispatchContextContract::external_unmanaged(
            "native_specialist_context_not_yet_managed",
        )
        .with_backend_kind(NATIVE_SPECIALIST_BACKEND_KIND)
        .with_agent_id(agent_id.clone())
        .with_risk("medium")
        .with_parent_session_key(Some(session_id.to_string()))
        .with_child_session_key(Some(agent_id.clone()));
        let agent = self
            .set_agent_context_contract(&agent_id, &session_id, &profile_id, native_contract)
            .unwrap_or(initial_agent);
        emit_native_specialist_event(
            &event_tx,
            methods::AGENT_UPDATED,
            json!({
                "session_id": session_id.clone(),
                "agent": agent,
            }),
        );

        let mut child_tools = tools.snapshot_excluding(&[]);
        child_tools.clear_spawn_only();
        let child_tools = Arc::new(child_tools);
        let mut worker =
            Agent::new_shared(AgentId::new(agent_id.clone()), llm, child_tools, memory)
                .with_config(agent_config.unwrap_or_else(native_specialist_agent_config))
                .with_workspace_root(cwd.clone());
        if let Some(system_prompt) = system_prompt {
            worker = worker.with_system_prompt(system_prompt);
        }
        // RFC-1: wire mofa_make for spawned workers too — child
        // registries inherit a shared catalog so the dispatcher must
        // resolve through the right registry handle.
        worker.wire_mofa_make_dispatcher();

        // #991 / M15-B — `cancel_token` was registered above (see the
        // P2 follow-up comment) before the agent was published. The
        // `tokio::select!` below short-circuits `process_message` with
        // an `interrupted` status when a notify lands, instead of
        // letting the model finish.
        let run = worker.process_message(&task, &[], Vec::new());
        tokio::pin!(run);
        let cancel_wait = cancel_token.notified();
        tokio::pin!(cancel_wait);
        let result = tokio::select! {
            biased;
            _ = &mut cancel_wait => {
                Err(eyre::eyre!("native specialist cancelled"))
            }
            result = &mut run => result,
        };
        let cancelled = !self.state().cancellations.contains_key(&agent_id)
            && self.agent_status_is_terminal(&agent_id);
        let outcome = crate::conversation_outcome::ConversationOutcome::from_result(result);
        let incomplete = outcome.is_incomplete();
        let (status, output, artifacts) = match outcome {
            crate::conversation_outcome::ConversationOutcome::Complete(response)
            | crate::conversation_outcome::ConversationOutcome::Incomplete { partial: response } => {
                let output = response.content.clone();
                let artifacts = native_specialist_artifacts(
                    &cwd,
                    &output,
                    response
                        .files_to_send
                        .iter()
                        .chain(response.files_modified.iter()),
                );
                (
                    if incomplete { "failed" } else { "completed" }.to_owned(),
                    crate::conversation_outcome::display_incomplete(output, incomplete),
                    artifacts,
                )
            }
            crate::conversation_outcome::ConversationOutcome::Failed(error) if cancelled => {
                let output = format!("Native specialist cancelled: {error}");
                ("interrupted".to_owned(), output, Vec::new())
            }
            crate::conversation_outcome::ConversationOutcome::Failed(error) => {
                let output = format!("Native specialist failed: {error}");
                ("failed".to_owned(), output, Vec::new())
            }
        };
        // Clear the registered handle regardless of outcome — by the
        // time we reach this point the worker has stopped running, so
        // any subsequent `signal_agent_cancellation` would be a no-op.
        self.deregister_agent_cancellation(&agent_id);

        if !output.is_empty() {
            self.append_agent_output(&agent_id, &session_id, &profile_id, &output)?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_OUTPUT_DELTA,
                json!({
                    "session_id": session_id.clone(),
                    "agent_id": agent_id.clone(),
                    "cursor": OutputCursor { offset: output.len() as u64 },
                    "text": output,
                }),
            );
        }

        if !artifacts.is_empty() {
            self.set_agent_artifacts(&agent_id, &session_id, &profile_id, artifacts.clone())?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_ARTIFACT_UPDATED,
                json!({
                    "session_id": session_id.clone(),
                    "agent_id": agent_id.clone(),
                    "artifacts": artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>(),
                }),
            );
        }

        let final_status = if self.agent_status_is_terminal(&agent_id) {
            self.agent_status(&agent_id).unwrap_or(status)
        } else {
            if !raw_task_id.is_empty() {
                if status == "completed" {
                    supervisor.mark_completed(
                        &raw_task_id,
                        artifacts
                            .iter()
                            .filter_map(|artifact| artifact.path.clone())
                            .collect(),
                    );
                    supervisor.set_m13b_projection(
                        &raw_task_id,
                        None,
                        None,
                        Some(output.chars().take(1200).collect()),
                        Some(artifacts.len() as u32),
                        None,
                    );
                } else {
                    supervisor.mark_failed(&raw_task_id, output.clone());
                    supervisor.set_m13b_projection(
                        &raw_task_id,
                        None,
                        None,
                        Some(output.chars().take(1200).collect()),
                        Some(artifacts.len() as u32),
                        None,
                    );
                }
            }
            let agent = self.set_agent_status(
                &agent_id,
                &session_id,
                &profile_id,
                &status,
                Some(output.chars().take(1200).collect()),
            )?;
            emit_native_specialist_event(
                &event_tx,
                methods::AGENT_UPDATED,
                json!({
                    "session_id": session_id.clone(),
                    "agent": agent,
                }),
            );
            status
        };

        Ok(NativeSpecialistRunResult {
            agent_id,
            task_id,
            status: final_status,
            output_len: output.len(),
            artifacts,
        })
    }

    pub(super) fn agent_status(&self, agent_id: &str) -> Option<String> {
        self.state()
            .agents
            .get(agent_id)
            .map(|agent| agent.status.clone())
    }

    pub(super) fn agent_status_is_terminal(&self, agent_id: &str) -> bool {
        self.agent_status(agent_id)
            .is_some_and(|status| is_agent_terminal_status(&status))
    }

    /// #991 / M15-B — register (or replace) the cancellation handle
    /// for `agent_id`. Returns the registered `Notify` so the worker
    /// can `notified()` on the same instance. Callers should drop
    /// their clone when they finish or transition the agent into a
    /// terminal state — the orchestrator clears the slot on
    /// `interrupt_agent` / `close_agent` after signalling.
    pub(crate) fn register_agent_cancellation(&self, agent_id: &str) -> Arc<tokio::sync::Notify> {
        let token = Arc::new(tokio::sync::Notify::new());
        self.state()
            .cancellations
            .insert(agent_id.to_owned(), token.clone());
        token
    }

    /// #991 / M15-B — drop the registered cancellation handle for
    /// `agent_id` (typically called by the runner once it has reached
    /// a terminal state and no longer wants to be wakeable). Safe to
    /// call when no handle is registered.
    pub(crate) fn deregister_agent_cancellation(&self, agent_id: &str) {
        self.state().cancellations.remove(agent_id);
    }

    /// #991 / M15-B — signal cancellation for the running agent task
    /// (if any) and drop the handle. Returns whether a handle was
    /// found. Used by `interrupt_agent` / `close_agent` to wake the
    /// worker after the in-memory terminal status has been stamped.
    ///
    /// #1127 codex P2 follow-up: use `notify_one()` instead of
    /// `notify_waiters()` so a notification that lands BEFORE the
    /// worker has had a chance to `.notified().await` is queued as
    /// a permit and consumed by the next await. With
    /// `notify_waiters()`, a fast interrupt that arrived in the
    /// window between agent publish (the `running` event) and the
    /// worker's first `notified()` await was silently lost.
    pub(crate) fn signal_agent_cancellation(&self, agent_id: &str) -> bool {
        let token = self.state().cancellations.remove(agent_id);
        if let Some(token) = token {
            token.notify_one();
            true
        } else {
            false
        }
    }

    /// #1021 / M17-C — stamp the dispatch context contract onto the agent record so subsequent `agent/updated` events surface `context_mode` / `context_refs` / `context_contract` to AppUI clients. Returns the freshly serialised agent JSON so callers can emit it through the supervisor event sink. Idempotent: the stored contract is overwritten on each call, mirroring how MCP dispatches stamp the most-recent contract on every response.
    pub(crate) fn set_agent_context_contract(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        contract: DispatchContextContract,
    ) -> Result<Value, RpcError> {
        let mut state = self.state();
        let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
        agent.context_contract = Some(contract);
        agent.updated_at_ms = now_ms();
        Ok(autonomy_agent_json(agent))
    }

    pub(crate) fn set_agent_status(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        status: &str,
        last_task: Option<String>,
    ) -> Result<Value, RpcError> {
        // Snapshot the updated record and release `self.state()` BEFORE
        // performing blocking `SupervisorStore` disk I/O so a contended
        // lockfile or compaction never stalls unrelated orchestrator calls.
        let (agent, store) = {
            let mut state = self.state();
            let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
            let mut agent = agent.clone();
            agent.status = status.to_owned();
            if let Some(last_task) = last_task {
                agent.last_task = Some(last_task);
            }
            agent.updated_at_ms = now_ms();
            (agent, state.supervisor_store.clone())
        };
        persist_agent_admission_with_store(store.as_ref(), &agent, None)
            .map_err(|error| agent_persist_error(&agent, error))?;
        let mut state = self.state();
        state.admitted_agent_ids.insert(agent.agent_id.clone());
        state.agents.insert(agent_id.to_owned(), agent.clone());
        let payload = autonomy_agent_json(&agent);
        if is_agent_terminal_status(&agent.status) {
            enqueue_agent_terminal_continuations(&mut state, &agent);
        }
        Ok(payload)
    }

    // The ping payload mirrors the wire contract field-for-field; bundling
    // the optional fields into a struct would drift from the RPC surface.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_agent_ping(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        ping_id: Option<String>,
        state_label: Option<String>,
        message: Option<String>,
        progress_percent: Option<u8>,
    ) -> Result<Value, RpcError> {
        let (agent, store, needs_admission, payload) = {
            let mut state = self.state();
            let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
            if !is_agent_terminal_status(&agent.status) {
                agent.status = "running".to_owned();
            }
            if let Some(message) = message.as_ref().filter(|message| !message.is_empty()) {
                agent.last_task = Some(message.clone());
            }
            agent.updated_at_ms = now_ms();
            let agent = agent.clone();
            let needs_admission = !state.admitted_agent_ids.contains(&agent.agent_id);
            let store = state.supervisor_store.clone();
            let payload = autonomy_agent_json(&agent);
            (agent, store, needs_admission, payload)
        };
        if let Some(store) = store {
            let this = self.clone();
            persist_agent_heartbeat_detached(
                store,
                agent,
                needs_admission,
                ping_id,
                state_label,
                message,
                progress_percent,
                this,
            );
        }
        Ok(payload)
    }

    pub(crate) fn append_agent_output(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<(), RpcError> {
        let mut state = self.state();
        let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(())
    }

    /// Set the agent record's output ONCE — only while it is still empty.
    ///
    /// Used by the background-task mirror at completion: a spawn child's
    /// supervisor-recorded `final_output` becomes the agent's readable
    /// output so `agent/output/read` (the TUI Tab agent view) renders the
    /// child's actual result instead of empty text (mini4 re-review:
    /// "sub-agent status shows, but nothing comes out"). Upserts fire on
    /// every status transition, so this must be idempotent; specialist
    /// agents that stream via `append_agent_output` are never empty here
    /// and are left untouched.
    pub(crate) fn set_agent_output_if_empty(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<bool, RpcError> {
        let mut state = self.state();
        let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
        if !agent.output.is_empty() {
            return Ok(false);
        }
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(true)
    }

    /// #15 R12-1 — set the agent record's output, OVERWRITING whatever is
    /// there. The gated stale-terminal re-forward branch of
    /// `upsert_background_task_agent` uses this: the store-seeded mark proves
    /// a PREVIOUS runtime delivered the verdict, but the restored record's
    /// output (derived from the persisted summary) may be stale or empty
    /// relative to the re-forwarded task's richer `final_output` — the
    /// production `final_output` is authoritative and must replace the
    /// mirror, not fill-if-empty behind it. The NON-gated path keeps the
    /// fill-once contract ([`Self::set_agent_output_if_empty`]) so a live
    /// streaming agent's output is never clobbered by a mirror upsert.
    pub(crate) fn set_agent_output_forced(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        text: &str,
    ) -> Result<bool, RpcError> {
        let mut state = self.state();
        let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
        agent.output.clear();
        agent.output.push_str(text);
        agent.updated_at_ms = now_ms();
        Ok(true)
    }

    pub(crate) fn set_agent_artifacts(
        &self,
        agent_id: &str,
        session_id: &SessionKey,
        profile_id: &str,
        artifacts: Vec<AgentArtifactRecord>,
    ) -> Result<Value, RpcError> {
        let (agent, store, payload) = {
            let mut state = self.state();
            let agent = scoped_agent_mut(&mut state, agent_id, session_id, profile_id)?;
            agent.artifacts = artifacts;
            agent.updated_at_ms = now_ms();
            let agent = agent.clone();
            let store = state.supervisor_store.clone();
            let payload = autonomy_agent_json(&agent);
            (agent, store, payload)
        };
        if let Some(store) = store {
            persist_agent_artifacts_with_store(store, agent);
        }
        Ok(payload)
    }
}

/// #1707 round 5 (board item #7) — process-singleton wrapper over
/// [`InProcessAgentOrchestrator::upsert_background_task_agent`], the shape
/// the two entry sinks (`forward_task_status_to_actor_inbox`,
/// `route_terminal_event_to_continuation_queue`'s Completed arm) and the
/// misc call sites already hold. The idempotency gate consults the SAME
/// orchestrator the upsert targets — `self`, not a re-fetched singleton —
/// so store-backed local orchestrators (tests, in-process peers) are gated
/// against their OWN delivered marks, not the process global's.
pub(crate) fn upsert_background_task_agent(
    task: &octos_agent::BackgroundTask,
    runtime_profile_id: Option<&str>,
) -> Result<Option<(SessionKey, Value)>, RpcError> {
    default_agent_orchestrator().upsert_background_task_agent(task, runtime_profile_id)
}

impl InProcessAgentOrchestrator {
    pub(crate) fn upsert_background_task_agent(
        &self,
        task: &octos_agent::BackgroundTask,
        runtime_profile_id: Option<&str>,
    ) -> Result<Option<(SessionKey, Value)>, RpcError> {
        let Some(session_id) = background_task_session_id(task) else {
            return Ok(None);
        };
        let (cwd, workspace_scope) = match background_task_workspace(task) {
            Ok(workspace) => workspace,
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "invalid task workspace; skipping mirror");
                return Ok(None);
            }
        };
        // #1707 round 5 (board item #7) — IDEMPOTENCY GATE for stale terminal
        // re-forwards. A terminal mirror whose delivery mark already hit in a
        // PREVIOUS runtime lifetime (a restart replay, or a task-status
        // re-forward into a fresh runtime) must not be re-upserted: the upsert
        // would look like a NEW agent admission into an already-joined group,
        // bump the scatter-join epoch, and re-emit a ScatterJoinComplete the
        // durable `last_joined_key` cannot swallow (the goal-clear incident's
        // 84 stale continuations came partly from exactly this). The
        // ChildCompleted side is already covered by `delivered_child_marks`;
        // gating HERE — before the epoch bump — closes the scatter half.
        // Because this is the shared sink for BOTH entry points
        // (`forward_task_status_to_actor_inbox` and
        // `route_terminal_event_to_continuation_queue`'s Completed arm), one
        // gate covers both.
        //
        // #7 round 3 (outer-loop 08:48): the gate is provenance+status ONLY —
        // a terminal passes through unless its delivered mark was
        // store-seeded with the SAME status. Non-terminal tasks, in-process
        // marks, and a status CHANGE (correction carries a different mark
        // status) all pass through.
        if task.status.is_terminal() {
            let profile_id = runtime_profile_id
                .filter(|profile| !profile.is_empty())
                .or_else(|| session_id.profile_id())
                .unwrap_or(MAIN_PROFILE_ID);
            if self.should_skip_stale_terminal_upsert(
                &session_id,
                profile_id,
                &background_task_agent_id(task),
                &background_task_agent_status(task),
            ) {
                // #1707 round 7 (board item #12, codex round-2 #7-gate
                // residue) — the gate splits into TWO steps.
                //
                // Step 1 (admission, what the gate BLOCKS): the re-forward
                // must not RE-ADMIT the agent record — the upsert would look
                // like a new admission into an already-joined group, bump the
                // scatter-join epoch, and re-emit a ScatterJoinComplete.
                //
                // Step 2 (reconciliation, what the gate must NOT skip): the
                // mirrors and the scatter repair still run.
                // `set_agent_output_if_empty` / `set_agent_artifacts` keep the
                // readable output/artifact mirrors fresh for `agent/output/
                // read`; `reconcile_scatter_for_existing_group` re-derives the
                // group's join key so a scatter whose persist failed in a
                // previous lifetime (child record durable, scatter record
                // missing — the round-7 crash window) is re-emitted instead
                // of being permanently suppressed by this very gate.
                tracing::debug!(
                    task_id = %task.id,
                    session = %session_id,
                    "stale terminal background-task re-forward suppressed for admission \
                     (store-seeded delivered mark); output/artifact refresh and scatter \
                     reconciliation still run"
                );
                let agent_id = background_task_agent_id(task);
                let artifacts = background_task_artifacts(task);
                if !artifacts.is_empty() {
                    let _ = self.set_agent_artifacts(&agent_id, &session_id, profile_id, artifacts);
                }
                if let Some(final_output) = task.final_output.as_deref() {
                    if !final_output.trim().is_empty() {
                        // #15 R12-1 — the gated branch FORCE-overwrites: the
                        // re-forwarded production `final_output` is
                        // authoritative over the restored (possibly stale)
                        // summary-derived mirror. The non-gated path keeps
                        // `set_agent_output_if_empty`.
                        let _ = self.set_agent_output_forced(
                            &agent_id,
                            &session_id,
                            profile_id,
                            final_output,
                        );
                    }
                }
                self.reconcile_scatter_for_existing_group(
                    &session_id,
                    profile_id,
                    workspace_scope.as_ref(),
                );
                return Ok(None);
            }
        }
        // mini5 soak fix: AppUI/TUI sessions use BARE session keys ("q5",
        // "test1") with no `profile:channel:chat` prefix, so
        // `SessionKey::profile_id()` is `None` and the terminal-agent
        // continuation used to fall back to `MAIN_PROFILE_ID` ("_main"). But
        // the owning turn actually runs under a real profile (e.g. "coding"
        // resolved from the connection / `session/open` `profile_id`), and
        // only THAT profile has a registered `ProfileRuntime`. Enqueuing the
        // `ChildCompleted` / `ScatterJoinComplete` continuation under "_main"
        // breaks re-entry two ways: a profile-scoped connection skips it in
        // `due_loop_targets` (profile mismatch) and an unscoped connection
        // drains it into a `run_standalone_turn` that fails closed with
        // `runtime_unavailable` (no runtime for "_main"). Either way the
        // task-completion notice never fires. Prefer the runtime profile the
        // caller threads in (mirrors `set_on_failure_signal`'s
        // `active_profile_id.or(routed_profile_id)` resolution); fall back to
        // the key-derived profile for channel sessions whose key DOES carry
        // it.
        let profile_id = runtime_profile_id
            .filter(|profile| !profile.is_empty())
            .or_else(|| session_id.profile_id())
            .unwrap_or(MAIN_PROFILE_ID)
            .to_owned();
        let agent_id = background_task_agent_id(task);
        let status = background_task_agent_status(task);
        let artifacts = background_task_artifacts(task);
        let task_id = task.id.parse::<TaskId>().ok();
        let last_task = background_task_last_task(task);

        let orchestrator = self;
        orchestrator.upsert_agent_scoped(
            AgentUpsert {
                agent_id: agent_id.clone(),
                parent_agent_id: Some("master".to_owned()),
                session_id: session_id.clone(),
                task_id,
                path: format!("master/{agent_id}"),
                role: task
                    .role
                    .clone()
                    .unwrap_or_else(|| "background_task".to_owned()),
                nickname: background_task_nickname(task),
                backend_kind: background_task_backend_kind(task),
                status,
                last_task,
                cwd,
                profile_id: profile_id.clone(),
            },
            workspace_scope,
        )?;
        // Refresh output only after checked admission succeeds.
        if task.status.is_terminal()
            && let Some(final_output) = task.final_output.as_deref()
            && !final_output.trim().is_empty()
        {
            let _ = self.set_agent_output_forced(
                &agent_id,
                &session_id,
                profile_id.as_str(),
                final_output,
            );
        }

        if !artifacts.is_empty() {
            let _ =
                orchestrator.set_agent_artifacts(&agent_id, &session_id, &profile_id, artifacts);
        }
        // Mini4 re-review follow-up: surface the child's supervisor-recorded
        // final output on the mirrored agent record so `agent/output/read` (the
        // TUI Tab agent view) has something to render. Idempotent — only fills
        // an empty record, and only once the task carries a final output.
        if let Some(final_output) = task.final_output.as_deref() {
            if !final_output.trim().is_empty() {
                let _ = orchestrator.set_agent_output_if_empty(
                    &agent_id,
                    &session_id,
                    &profile_id,
                    final_output,
                );
            }
        }
        // Serialize after the successful output/artifact refresh so observers
        // publish the same snapshot exposed by agent/output/read.
        let state = self.state();
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id,
                session_id: Some(session_id.clone()),
                profile_id,
            },
        )?;
        Ok(Some((session_id, autonomy_agent_json(agent))))
    }
}

pub(super) fn update_agent_terminal_status(
    orchestrator: &InProcessAgentOrchestrator,
    request: AgentRequest,
    status: &str,
    interrupted: bool,
    closed: bool,
) -> Result<Value, RpcError> {
    let mut state = orchestrator.state();
    let Some(agent) = state.agents.get_mut(&request.agent_id) else {
        return Err(agent_not_found_error(&request));
    };
    ensure_agent_control_scope(agent, request.session_id.as_ref(), &request.profile_id)?;
    if agent.status == status {
        return Ok(json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "status": agent.status,
            "ok": true,
            "interrupted": interrupted,
            "closed": closed,
            "already_terminal": true
        }));
    }
    if is_agent_terminal_status(&agent.status) {
        let mut error = autonomy_error(
            kinds::AGENT_CONTROL_UNAVAILABLE,
            "agent is already terminal",
            request.session_id.as_ref().or(Some(&agent.session_id)),
            Some(&request.profile_id),
            Some(("agent_id", agent.agent_id.as_str())),
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("current_status".into(), json!(agent.status));
            data.insert("requested_status".into(), json!(status));
        }
        return Err(error);
    }
    agent.status = status.into();
    agent.updated_at_ms = now_ms();
    let agent = agent.clone();
    enqueue_agent_terminal_continuations(&mut state, &agent);
    Ok(json!({
        "agent_id": agent.agent_id,
        "session_id": agent.session_id,
        "status": agent.status,
        "ok": true,
        "interrupted": interrupted,
        "closed": closed,
        "already_terminal": false
    }))
}

pub(super) fn get_agent<'a>(
    state: &'a AutonomyRuntimeState,
    request: &AgentRequest,
) -> Result<&'a AutonomyAgentRecord, RpcError> {
    // A task ID can alias an agent ID. Require a session for alias lookup
    // so the ownership check cannot fall back to profile scope.
    let direct = state.agents.get(&request.agent_id);
    let agent = if let Some(found) = direct {
        found
    } else if request.session_id.is_some() {
        match state.agents.values().find(|candidate| {
            candidate
                .task_id
                .as_ref()
                .is_some_and(|task| task.to_string() == request.agent_id)
        }) {
            Some(found) => found,
            None => return Err(agent_not_found_error(request)),
        }
    } else {
        return Err(agent_not_found_error(request));
    };
    ensure_agent_control_scope(agent, request.session_id.as_ref(), &request.profile_id)?;
    Ok(agent)
}

pub(super) fn scoped_agent_mut<'a>(
    state: &'a mut AutonomyRuntimeState,
    agent_id: &str,
    session_id: &SessionKey,
    profile_id: &str,
) -> Result<&'a mut AutonomyAgentRecord, RpcError> {
    let agent = state.agents.get_mut(agent_id).ok_or_else(|| {
        agent_not_found_error(&AgentRequest {
            agent_id: agent_id.to_owned(),
            session_id: Some(session_id.clone()),
            profile_id: profile_id.to_owned(),
        })
    })?;
    ensure_agent_control_scope(agent, Some(session_id), profile_id)?;
    Ok(agent)
}

pub(super) fn ensure_agent_control_scope(
    agent: &AutonomyAgentRecord,
    requested_session_id: Option<&SessionKey>,
    profile_id: &str,
) -> Result<(), RpcError> {
    ensure_entity_scope(
        kinds::AGENT_CONTROL_FORBIDDEN,
        "agent",
        ("agent_id", &agent.agent_id),
        &agent.profile_id,
        &agent.session_id,
        requested_session_id,
        profile_id,
    )
}

pub(super) fn background_task_session_id(task: &octos_agent::BackgroundTask) -> Option<SessionKey> {
    task.session_key
        .as_deref()
        .or(task.parent_session_key.as_deref())
        .or(task.child_session_key.as_deref())
        .filter(|value| !value.is_empty())
        .map(|value| SessionKey(value.to_owned()))
}

pub(super) fn background_task_agent_id(task: &octos_agent::BackgroundTask) -> String {
    task.child_session_key
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| {
            format!(
                "task-{}",
                value
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                    .collect::<String>()
            )
        })
        .unwrap_or_else(|| format!("task-{}", task.id))
}

pub(super) fn background_task_agent_status(task: &octos_agent::BackgroundTask) -> String {
    match &task.status {
        octos_agent::TaskStatus::Spawned | octos_agent::TaskStatus::Running => "running",
        octos_agent::TaskStatus::Completed => "completed",
        octos_agent::TaskStatus::Failed => "failed",
        octos_agent::TaskStatus::Cancelled => "interrupted",
        // A parked task is awaiting reattachment and has no verdict.
        octos_agent::TaskStatus::Parked => "parked",
    }
    .to_owned()
}

pub(super) fn background_task_backend_kind(task: &octos_agent::BackgroundTask) -> String {
    // Peers also receive child session keys. Their tool identity
    // distinguishes lifetime records from spawned turns.
    if task.tool_name == "peer_handoff" {
        PEER_HANDOFF_BACKEND_KIND.to_owned()
    } else if task.child_session_key.is_some() {
        "spawn_child_session".to_owned()
    } else {
        format!("task_supervisor:{}", task.tool_name)
    }
}

pub(super) fn background_task_nickname(task: &octos_agent::BackgroundTask) -> String {
    let phase = task
        .runtime_detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<Value>(detail).ok())
        .and_then(|detail| {
            detail
                .get("workflow_kind")
                .and_then(Value::as_str)
                .or_else(|| detail.get("current_phase").and_then(Value::as_str))
                .map(str::to_owned)
        });
    match phase {
        Some(phase) if !phase.is_empty() => format!("{} {}", task.tool_name, phase),
        _ => task.tool_name.clone(),
    }
}

pub(super) fn background_task_last_task(task: &octos_agent::BackgroundTask) -> Option<String> {
    if let Some(error) = task.error.as_deref().filter(|error| !error.is_empty()) {
        return Some(error.chars().take(1200).collect());
    }
    if let Some(message) = task
        .runtime_detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<Value>(detail).ok())
        .and_then(|detail| {
            detail
                .get("progress_message")
                .and_then(Value::as_str)
                .or_else(|| detail.get("current_phase").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .filter(|message| !message.is_empty())
    {
        return Some(message.chars().take(1200).collect());
    }
    if !task.output_files.is_empty() {
        return Some(format!(
            "{} completed with {} output file(s)",
            task.tool_name,
            task.output_files.len()
        ));
    }
    Some(format!("{} {}", task.tool_name, task.status.as_str()))
}

pub(super) fn background_task_workspace(
    task: &octos_agent::BackgroundTask,
) -> std::io::Result<(Option<String>, Option<WorkspaceScope>)> {
    let scope = match task
        .workspace_root
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(stamp) if task.tool_name == "peer_handoff" => WorkspaceScope::from_peer_stamp(stamp)?,
        Some(root) => WorkspaceScope::from_argument(root)?,
        None => task
            .output_files
            .first()
            .and_then(|path| Path::new(path).parent())
            .and_then(WorkspaceScope::from_path),
    };
    Ok((scope.as_ref().map(WorkspaceScope::display_path), scope))
}

pub(super) fn background_task_artifacts(
    task: &octos_agent::BackgroundTask,
) -> Vec<AgentArtifactRecord> {
    task.output_files
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let title = Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(path)
                .to_owned();
            AgentArtifactRecord {
                id: format!("output-{:02}", index + 1),
                title,
                kind: "file".to_owned(),
                status: "ready".to_owned(),
                path: Some(path.clone()),
                content: None,
            }
        })
        .collect()
}

pub(super) fn agent_persist_error(agent: &AutonomyAgentRecord, error: std::io::Error) -> RpcError {
    tracing::warn!(agent_id = %agent.agent_id, session = %agent.session_id,
        profile = %agent.profile_id, %error, "agent admission/child snapshot persist failed; publication blocked");
    autonomy_error(
        kinds::AGENT_CONTROL_UNAVAILABLE,
        format!("agent admission/child snapshot persist failed: {error}"),
        Some(&agent.session_id),
        Some(&agent.profile_id),
        Some(("agent_id", agent.agent_id.as_str())),
    )
}

pub(super) fn persist_agent_admission(
    state: &AutonomyRuntimeState,
    agent: &AutonomyAgentRecord,
    cohort: Option<CohortEpochAdmission>,
) -> std::io::Result<()> {
    persist_agent_admission_with_store(state.supervisor_store.as_ref(), agent, cohort)
}

pub(super) fn persist_agent_admission_with_store(
    store: Option<&SupervisorStore>,
    agent: &AutonomyAgentRecord,
    cohort: Option<CohortEpochAdmission>,
) -> std::io::Result<()> {
    let Some(store) = store else {
        return Ok(());
    };
    let group_id = agent_continuation_group_id(agent);
    let observed_at_ms = now_ms_u64();
    let mut group = SupervisedGroupRecord::new(group_id.clone(), observed_at_ms);
    group.parent_session_id = Some(agent.session_id.to_string());
    group.objective = agent.last_task.clone();
    let mut child = ChildAgentRecord::new(group_id, agent.agent_id.clone(), observed_at_ms);
    child.label = Some(agent.nickname.clone());
    child.profile_id = Some(agent.profile_id.clone());
    child.task = agent.last_task.clone();
    child.workspace_path = agent.cwd.clone();
    child.metadata = supervisor_metadata_for_agent(agent);
    child.terminal = match agent.status.as_str() {
        "completed" => Some(TerminalState::completed(
            observed_at_ms,
            agent.last_task.clone(),
        )),
        "failed" => Some(TerminalState::failed(
            observed_at_ms,
            None,
            agent.last_task.clone(),
        )),
        "interrupted" | "closed" => Some(TerminalState::cancelled(
            observed_at_ms,
            agent.last_task.clone(),
        )),
        _ => None,
    };
    child.status = match agent.status.as_str() {
        "completed" => ChildStatus::Completed,
        "failed" => ChildStatus::Failed,
        "interrupted" | "closed" => ChildStatus::Cancelled,
        _ => ChildStatus::Running,
    };
    store.record_agent_admitted(group, child, cohort)?;
    Ok(())
}

pub(super) fn persist_agent_terminal(state: &AutonomyRuntimeState, agent: &AutonomyAgentRecord) {
    let Some(store) = state.supervisor_store.clone() else {
        return;
    };
    let agent = agent.clone();
    store.spawn_best_effort(move |store| {
        if let Err(error) = persist_agent_admission_with_store(Some(&store), &agent, None) {
            tracing::warn!(agent_id = %agent.agent_id, %error, "terminal child snapshot persist failed");
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_agent_heartbeat_detached(
    store: SupervisorStore,
    agent: AutonomyAgentRecord,
    needs_admission: bool,
    ping_id: Option<String>,
    state_label: Option<String>,
    message: Option<String>,
    progress_percent: Option<u8>,
    orchestrator: InProcessAgentOrchestrator,
) {
    let group_id = agent_continuation_group_id(&agent);
    let mut metadata = SupervisorMetadata::new();
    metadata.insert("backend_kind".into(), json!(agent.backend_kind));
    let ping = HeartbeatPing {
        group_id,
        child_id: agent.agent_id.clone(),
        ping_id,
        observed_at_ms: now_ms_u64(),
        state: state_label,
        message,
        progress_percent,
        metadata,
    };
    store.spawn_best_effort(move |store| {
        if needs_admission {
            if let Err(error) = persist_agent_admission_with_store(Some(&store), &agent, None) {
                tracing::warn!(agent_id = %agent.agent_id, %error, "heartbeat child snapshot persist failed");
                return;
            }
            orchestrator.state().admitted_agent_ids.insert(agent.agent_id.clone());
        }
        let _ = store.record_heartbeat(ping);
    });
}

pub(super) fn persist_agent_artifacts_with_store(
    store: SupervisorStore,
    agent: AutonomyAgentRecord,
) {
    let group_id = agent_continuation_group_id(&agent);
    let records: Vec<SupervisorArtifactRecord> = agent
        .artifacts
        .iter()
        .filter_map(|artifact| {
            let path = artifact.path.clone()?;
            Some(SupervisorArtifactRecord {
                group_id: group_id.clone(),
                child_id: Some(agent.agent_id.clone()),
                artifact_id: artifact.id.clone(),
                kind: artifact.kind.clone(),
                path,
                display_name: Some(artifact.title.clone()),
                version: now_ms_u64(),
                updated_at_ms: now_ms_u64(),
                sha256: None,
                bytes: artifact
                    .content
                    .as_ref()
                    .and_then(|content| content.len().try_into().ok()),
                metadata: SupervisorMetadata::new(),
            })
        })
        .collect();
    if records.is_empty() {
        return;
    }
    store.spawn_best_effort(move |store| {
        for record in records {
            let _ = store.record_artifact_updated(record);
        }
    });
}

pub(super) fn restore_agents_from_supervisor_state(
    state: &mut AutonomyRuntimeState,
    supervisor_state: &SupervisorState,
) {
    for child in supervisor_state.children.values() {
        let Some((session_id, profile_id)) =
            restored_agent_scope(child, supervisor_state.groups.get(&child.group_id))
        else {
            continue;
        };
        let artifacts = supervisor_state
            .artifacts
            .values()
            .filter(|artifact| {
                artifact.group_id == child.group_id
                    && artifact.child_id.as_deref() == Some(child.child_id.as_str())
            })
            .map(restored_agent_artifact)
            .collect::<Vec<_>>();
        let status = restored_agent_status(child);
        let updated_at_ms = child.updated_at_ms.try_into().unwrap_or(i64::MAX);
        let created_at_ms = child.started_at_ms.try_into().unwrap_or(i64::MAX);
        // Validated before restore.
        let workspace_scope = persisted_child_scope(child).ok().flatten();
        let agent = AutonomyAgentRecord {
            agent_id: child.child_id.clone(),
            parent_agent_id: supervisor_metadata_str(&child.metadata, "parent_agent_id")
                .map(str::to_owned),
            session_id,
            task_id: None,
            path: supervisor_metadata_str(&child.metadata, "path")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("{}/{}", child.group_id, child.child_id)),
            role: supervisor_metadata_str(&child.metadata, "role")
                .unwrap_or("worker")
                .to_owned(),
            nickname: child
                .label
                .clone()
                .or_else(|| supervisor_metadata_str(&child.metadata, "nickname").map(str::to_owned))
                .unwrap_or_else(|| child.child_id.clone()),
            // Peer provenance preserves lifetime identity even when a child
            // session key is present, keeping peers out of scatter rosters.
            backend_kind: if legacy_peer_workspace_provenance(child) {
                PEER_HANDOFF_BACKEND_KIND.to_owned()
            } else {
                supervisor_metadata_str(&child.metadata, "backend_kind")
                    .unwrap_or("restored")
                    .to_owned()
            },
            status,
            last_task: restored_agent_last_task(child),
            cwd: workspace_scope.as_ref().map(WorkspaceScope::display_path),
            workspace_scope,
            profile_id,
            output: restored_agent_output(child),
            artifacts,
            created_at_ms,
            updated_at_ms,
            context_contract: None,
            restored: true,
        };
        // Restoring a roster member repeats an existing admission. Only a
        // newly admitted child can advance the join epoch.
        state.agents.insert(agent.agent_id.clone(), agent);
    }
}

pub(super) fn restored_agent_scope(
    child: &ChildAgentRecord,
    group: Option<&SupervisedGroupRecord>,
) -> Option<(SessionKey, String)> {
    let session_id = supervisor_metadata_str(&child.metadata, "session_id")
        .or_else(|| group.and_then(|group| group.parent_session_id.as_deref()))?;
    let session_key = SessionKey(session_id.to_owned());
    let profile_id = child
        .profile_id
        .clone()
        .or_else(|| supervisor_metadata_str(&child.metadata, "profile_id").map(str::to_owned))
        .or_else(|| session_key.profile_id().map(str::to_owned))?;
    Some((session_key, profile_id))
}

pub(super) fn restored_agent_status(child: &ChildAgentRecord) -> String {
    if let Some(terminal) = child.terminal.as_ref() {
        return match &terminal.kind {
            TerminalKind::Completed => "completed",
            TerminalKind::Failed => "failed",
            TerminalKind::Cancelled => "interrupted",
        }
        .to_owned();
    }
    match &child.status {
        // In-process children cannot outlive the server. A running snapshot at
        // boot represents an interrupted task.
        ChildStatus::Starting | ChildStatus::Running => "interrupted",
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Cancelled => "interrupted",
    }
    .to_owned()
}

pub(super) fn restored_agent_last_task(child: &ChildAgentRecord) -> Option<String> {
    child
        .terminal
        .as_ref()
        .and_then(|terminal| terminal.message.clone().or_else(|| terminal.reason.clone()))
        .or_else(|| child.task.clone())
}

pub(super) fn restored_agent_output(child: &ChildAgentRecord) -> String {
    restored_agent_last_task(child)
        .map(|summary| format!("{summary}\n"))
        .unwrap_or_default()
}

pub(super) fn restored_agent_artifact(artifact: &SupervisorArtifactRecord) -> AgentArtifactRecord {
    AgentArtifactRecord {
        id: artifact.artifact_id.clone(),
        title: artifact
            .display_name
            .clone()
            .unwrap_or_else(|| artifact.artifact_id.clone()),
        kind: artifact.kind.clone(),
        status: "ready".to_owned(),
        path: Some(artifact.path.clone()),
        content: None,
    }
}

pub(super) struct AgentOutputWindow {
    pub(super) start_offset: usize,
    pub(super) end_offset: usize,
    pub(super) text: String,
}

pub(super) fn agent_output_window(
    text: &str,
    cursor: Option<&OutputCursor>,
    limit: Option<usize>,
) -> AgentOutputWindow {
    let start_offset = agent_output_cursor_offset(cursor, text);
    let limit = limit.unwrap_or(usize::MAX);
    let mut end_offset = start_offset.saturating_add(limit).min(text.len());
    while end_offset > start_offset && !text.is_char_boundary(end_offset) {
        end_offset -= 1;
    }

    AgentOutputWindow {
        start_offset,
        end_offset,
        text: text[start_offset..end_offset].to_owned(),
    }
}

pub(super) fn agent_output_cursor_offset(cursor: Option<&OutputCursor>, text: &str) -> usize {
    let Some(cursor) = cursor else {
        return 0;
    };
    let mut offset = usize::try_from(cursor.offset)
        .unwrap_or(usize::MAX)
        .min(text.len());
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

pub(super) fn autonomy_agent_json(agent: &AutonomyAgentRecord) -> Value {
    // Keep context_refs array-shaped on the wire even when a child has
    // only one reference.
    let context_mode = agent
        .context_contract
        .as_ref()
        .map(|contract| contract.mode.clone());
    let context_refs: Vec<String> = agent
        .context_contract
        .as_ref()
        .and_then(|contract| contract.context_ref.clone())
        .map(|context_ref| vec![context_ref])
        .unwrap_or_default();
    let context_contract = agent
        .context_contract
        .as_ref()
        .and_then(|contract| serde_json::to_value(contract).ok());
    json!({
        "agent_id": agent.agent_id,
        "parent_agent_id": agent.parent_agent_id,
        "session_id": agent.session_id,
        "task_id": agent.task_id.as_ref().map(ToString::to_string),
        "path": agent.path,
        "role": agent.role,
        "nickname": agent.nickname,
        "title": agent.nickname,
        "backend_kind": agent.backend_kind,
        "status": agent.status,
        "last_task": agent.last_task,
        "summary": agent.last_task,
        "output_tail": if agent.output.is_empty() {
            None
        } else {
            Some(agent.output.chars().rev().take(1200).collect::<Vec<_>>().into_iter().rev().collect::<String>())
        },
        "cwd": agent.cwd,
        "profile_id": agent.profile_id,
        "runtime_policy_stamp": {
            "profile_id": agent.profile_id,
            "sandbox": "workspace-write",
            "approval_policy": "on-request",
            "tool_policy_id": "coding-v1"
        },
        "artifact_count": agent.artifacts.len(),
        "artifacts": agent.artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>(),
        "context_mode": context_mode,
        "context_refs": context_refs,
        "context_contract": context_contract,
        "created_at_ms": agent.created_at_ms,
        "updated_at_ms": agent.updated_at_ms,
    })
}

pub(super) fn agent_artifact_json(artifact: &AgentArtifactRecord) -> Value {
    json!({
        "id": artifact.id,
        "title": artifact.title,
        "kind": artifact.kind,
        "status": artifact.status,
    })
}

/// Match recognizable credentials so encoded artifact data and
/// hexadecimal evidence survive redaction.
pub(super) fn redact_artifact_secrets(input: &str) -> std::borrow::Cow<'_, str> {
    use regex::Regex;
    use std::sync::LazyLock;

    /// Handle the specific key prefix before the generic sk- matcher.
    static ANTHROPIC_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"sk-ant-[A-Za-z0-9_-]{20,}").unwrap());
    static OPENAI_KEY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"sk-[A-Za-z0-9_-]{20,}").unwrap());
    static AWS_KEY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"AKIA[0-9A-Z]{16}").unwrap());
    static GITHUB_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:ghp_|gho_|ghs_|ghr_|github_pat_)[A-Za-z0-9_]{20,}").unwrap()
    });
    static GITLAB_TOKEN_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"glpat-[A-Za-z0-9_-]{20,}").unwrap());
    static BEARER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Bearer\s+[A-Za-z0-9_.+/=-]{20,}").unwrap());
    static SECRET_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(?:password|secret|api_key|apikey|access_token|auth_token|private_key)\s*[=:]\s*["']?[A-Za-z0-9_.+/=-]{8,}["']?"#,
        )
        .unwrap()
    });

    fn redact(text: &str) -> String {
        let prefix: String = text.chars().take(4).collect();
        format!("{prefix}...[credential-redacted]")
    }

    let after_anth = ANTHROPIC_KEY_RE
        .replace_all(input, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_openai = OPENAI_KEY_RE
        .replace_all(&after_anth, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_aws = AWS_KEY_RE
        .replace_all(&after_openai, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_gh = GITHUB_TOKEN_RE
        .replace_all(&after_aws, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_gl = GITLAB_TOKEN_RE
        .replace_all(&after_gh, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_bearer = BEARER_RE
        .replace_all(&after_gl, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    let after_assign = SECRET_ASSIGN_RE
        .replace_all(&after_bearer, |caps: &regex::Captures<'_>| redact(&caps[0]))
        .into_owned();
    if after_assign == input {
        std::borrow::Cow::Borrowed(input)
    } else {
        std::borrow::Cow::Owned(after_assign)
    }
}

pub(super) fn emit_native_specialist_event(
    sender: &Option<NativeSpecialistEventSender>,
    method: &'static str,
    params: Value,
) {
    if let Some(sender) = sender {
        let _ = sender.send(NativeSpecialistAppUiEvent { method, params });
    }
}

pub(super) fn native_specialist_agent_config() -> AgentConfig {
    AgentConfig {
        max_iterations: 20,
        suppress_auto_send_files: true,
        ..Default::default()
    }
}

pub(super) fn native_specialist_artifacts<'a>(
    cwd: &Path,
    output: &str,
    files: impl Iterator<Item = &'a PathBuf>,
) -> Vec<AgentArtifactRecord> {
    let mut artifacts = Vec::new();
    if !output.trim().is_empty() {
        artifacts.push(AgentArtifactRecord {
            id: NATIVE_SPECIALIST_SUMMARY_ARTIFACT_ID.to_owned(),
            title: "Specialist summary".to_owned(),
            kind: "markdown".to_owned(),
            status: "ready".to_owned(),
            path: None,
            content: Some(output.to_owned()),
        });
    }

    let mut seen_paths = BTreeSet::new();
    for path in files {
        let resolved = if path.is_relative() {
            cwd.join(path)
        } else {
            path.clone()
        };
        let display_path = resolved.to_string_lossy().into_owned();
        if !seen_paths.insert(display_path.clone()) {
            continue;
        }
        let file_name = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("artifact")
            .to_owned();
        let artifact_id = sanitize_artifact_id(&file_name, artifacts.len() + 1);
        let (status, content) = read_small_text_artifact(&resolved);
        artifacts.push(AgentArtifactRecord {
            id: artifact_id,
            title: file_name,
            kind: artifact_kind(&resolved),
            status,
            path: Some(display_path),
            content,
        });
    }
    artifacts
}

pub(super) fn sanitize_artifact_id(file_name: &str, fallback_index: usize) -> String {
    let id = file_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if id.is_empty() {
        format!("artifact-{fallback_index}")
    } else {
        id
    }
}

pub(super) fn artifact_kind(path: &Path) -> String {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("md" | "markdown") => "markdown",
        Some("json") => "json",
        Some("html" | "htm") => "html",
        Some("png" | "jpg" | "jpeg" | "gif" | "webp") => "image",
        Some("mp3" | "wav" | "m4a" | "ogg") => "audio",
        Some("mp4" | "mov" | "webm") => "video",
        _ => "file",
    }
    .to_owned()
}

pub(super) fn read_small_text_artifact(path: &Path) -> (String, Option<String>) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return ("missing".to_owned(), None);
    };
    if !metadata.is_file() || metadata.len() > NATIVE_SPECIALIST_ARTIFACT_CONTENT_MAX_BYTES as u64 {
        return ("ready".to_owned(), None);
    }
    match std::fs::read_to_string(path) {
        Ok(content) => ("ready".to_owned(), Some(content)),
        Err(_) => ("ready".to_owned(), None),
    }
}

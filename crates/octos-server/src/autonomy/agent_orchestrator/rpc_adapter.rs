//! `AgentOrchestrator` RPC trait implementation over `InProcessAgentOrchestrator`.

use super::*;

impl AgentOrchestrator for InProcessAgentOrchestrator {
    fn list_agents(&self, request: AgentListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let scoped_profile_id = request
            .connection_profile_id
            .as_deref()
            .unwrap_or(&request.profile_id);
        let agents = state
            .agents
            .values()
            // Ghost-roster fix: records rebuilt from the supervisor store at
            // boot are dead history from a PREVIOUS server lifetime (the
            // replay flips still-running ones to "interrupted"). They stay
            // individually queryable, but must not populate a fresh
            // lifetime's roster — the client strip would resurface them as
            // chips forever on every rehydration.
            .filter(|agent| !agent.restored)
            .filter(|agent| {
                request
                    .session_id
                    .as_ref()
                    .is_none_or(|session_id| session_controls_target(session_id, &agent.session_id))
            })
            .filter(|agent| {
                // Scope by the agent's OWNER profile, exactly like the read
                // path (`ensure_agent_control_scope`, which forbids
                // `agent.profile_id != profile_id`). An unscoped (admin,
                // `connection_profile_id == None`) connection sees every
                // agent. A profile-scoped connection sees only agents it owns.
                //
                // P1 fix: the removed `|| agent.session_id.profile_id().is_none()`
                // clause admitted EVERY bare-session (profile-less) agent to
                // EVERY scoped connection. Because a bare session whose spawn
                // did not thread a runtime profile resolves to `MAIN_PROFILE_ID`
                // ("_main"), that leaked a `_main`/other-tenant agent's
                // output_tail / task / cwd (see `autonomy_agent_json`) to a
                // tenant-B connection — while the read RPCs would forbid the
                // same agent. A bare-session agent owned by the caller already
                // matches on `agent.profile_id == scoped_profile_id`; one that
                // does not is out of scope and must not appear.
                request.connection_profile_id.is_none() || agent.profile_id == scoped_profile_id
            })
            .map(autonomy_agent_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "agents": agents
        }))
    }

    fn read_agent_status(&self, request: AgentRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let agent = get_agent(&state, &request)?;
        Ok(json!({
            "session_id": agent.session_id,
            "agent": autonomy_agent_json(agent)
        }))
    }

    fn read_agent_output(&self, request: AgentOutputRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let profile_id = request.profile_id.clone();
        let cursor = request.cursor;
        let limit = request.limit;
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id: request.agent_id,
                session_id: request.session_id,
                profile_id,
            },
        )?;
        let window = agent_output_window(&agent.output, cursor.as_ref(), limit);
        Ok(json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "source": "runtime",
            "text": window.text,
            "messages": [],
            "cursor": { "offset": window.start_offset },
            "next_cursor": { "offset": window.end_offset },
            "has_more": window.end_offset < agent.output.len(),
            "complete": matches!(agent.status.as_str(), "completed" | "failed" | "interrupted" | "closed")
        }))
    }

    fn list_agent_artifacts(
        &self,
        request: AgentRequest,
        task_id: Option<&str>,
    ) -> Result<Value, RpcError> {
        let state = self.state();
        let agent = get_agent(&state, &request)?;
        let mut result = json!({
            "agent_id": agent.agent_id,
            "session_id": agent.session_id,
            "artifacts": agent.artifacts.iter().map(agent_artifact_json).collect::<Vec<_>>()
        });
        if let Some(task_id) = task_id {
            let session = request
                .session_id
                .as_ref()
                .ok_or_else(|| RpcError::invalid_params("task_id requires session_id"))?;
            let bound_id = agent.task_id.as_ref().map(ToString::to_string);
            if bound_id.as_deref() != Some(task_id) {
                return Err(RpcError::invalid_params(
                    "task_id does not match the resolved agent",
                ));
            }
            result["session_id"] = json!(session);
            result["task_id"] = json!(task_id);
        }
        Ok(result)
    }

    fn read_agent_artifact(&self, request: AgentArtifactReadRequest) -> Result<Value, RpcError> {
        if request.artifact_id.is_none() && request.path.is_none() {
            return Err(agent_invalid_params_error(
                AGENT_ARTIFACT_SELECTOR_INVALID,
                "agent artifact read requires artifact_id or path",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("agent_id", request.agent_id.as_str())),
            ));
        }
        let state = self.state();
        let agent = get_agent(
            &state,
            &AgentRequest {
                agent_id: request.agent_id,
                session_id: request.session_id,
                profile_id: request.profile_id.clone(),
            },
        )?;
        let requested_id = request
            .artifact_id
            .as_deref()
            .or(request.path.as_deref())
            .unwrap_or("unknown");
        if let Some(artifact) = agent.artifacts.iter().find(|artifact| {
            request
                .artifact_id
                .as_ref()
                .is_some_and(|id| id == &artifact.id)
                || request
                    .path
                    .as_ref()
                    .is_some_and(|path| artifact.path.as_ref() == Some(path))
        }) {
            // #967 / M13-C — redact well-known credential patterns from
            // artifact `content` before returning it to the AppUI client.
            // The orchestrator may surface child-task artifacts to a
            // parent session through this RPC, and any leaked provider
            // key / bearer token / AWS access key in the payload would
            // become reachable by every successful parent-controls-child
            // caller. See `redact_artifact_secrets` for the full pattern
            // set (intentionally a conservative subset of
            // `octos_agent::sanitize` so legitimate evidence payloads —
            // long hex digests, base64 blobs — pass through unchanged).
            let content = artifact
                .content
                .as_deref()
                .map(|raw| redact_artifact_secrets(raw).into_owned());
            return Ok(json!({
                "agent_id": agent.agent_id,
                "session_id": agent.session_id,
                "artifact": agent_artifact_json(artifact),
                "content": content,
            }));
        }
        Err(autonomy_error(
            kinds::AGENT_ARTIFACT_DENIED,
            "agent artifact is not available",
            Some(&agent.session_id),
            Some(&request.profile_id),
            Some(("artifact_id", requested_id)),
        ))
    }

    fn interrupt_agent(&self, request: AgentRequest) -> Result<Value, RpcError> {
        // #1127 codex P1 follow-up to #991 / M15-B: validate AND stamp
        // the terminal state BEFORE we wake the worker. The prior shape
        // signaled first, which (a) let any same-profile caller wake +
        // remove another session's cancellation token even when the
        // RPC would later return forbidden, and (b) on multithreaded
        // runtimes let an authorized interrupt wake the worker before
        // the status flip became visible — so workers raced through
        // their wrap-up code and reported `failed` instead of
        // `interrupted`/`closed`. `update_agent_terminal_status` does
        // the scope check + stamp under the same state lock, so we
        // only signal after a successful stamp.
        let agent_id = request.agent_id.clone();
        let result = update_agent_terminal_status(self, request, "interrupted", true, false)?;
        self.signal_agent_cancellation(&agent_id);
        Ok(result)
    }

    fn close_agent(&self, request: AgentRequest) -> Result<Value, RpcError> {
        // #1127 codex P1 follow-up to #991 / M15-B: validate + stamp,
        // then signal — see `interrupt_agent` for the rationale.
        let agent_id = request.agent_id.clone();
        let result = update_agent_terminal_status(self, request, "closed", false, true)?;
        self.signal_agent_cancellation(&agent_id);
        Ok(result)
    }

    fn get_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError> {
        // #1666 residue — resolve the wire session id to its cwd-scoped store
        // identity so a `goal_get` in folder B never returns folder A's goal
        // (both reuse the same wire key `<profile>:local:tui#coding`). The
        // response still echoes the plain wire `request.session_id`.
        let key = self.scoped_goal_key(&request.session_id);
        let state = self.state();
        let goal = state
            .goals
            .get(&key)
            .filter(|goal| goal.profile_id == request.profile_id)
            .map(autonomy_goal_json);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": goal
        }))
    }

    fn set_goal(&self, request: GoalSetRequest) -> Result<Value, RpcError> {
        let objective = request.objective.trim();
        if objective.is_empty() || objective.len() > MAX_OBJECTIVE_BYTES {
            return Err(scoped_error(
                kinds::GOAL_INVALID_STATE,
                "goal objective is empty or exceeds backend policy limit",
                &request.session_id,
                &request.profile_id,
            ));
        }
        let requested_status = request.status.as_deref();
        // #25 — `archived` is deliberately NOT in this enum: it is a
        // TERMINAL, operator-only status reachable exclusively through
        // [`Self::operator_transition_goal`] (the `goal archive` exit), so
        // neither the model NOR the user wire path can forge an archive (or
        // un-archive). Every other status is settable here.
        if requested_status.is_some_and(|status| {
            !matches!(
                status,
                "active" | "paused" | "budget_limited" | "complete" | "blocked"
            )
        }) {
            return Err(scoped_error(
                kinds::GOAL_INVALID_STATE,
                "unsupported goal status",
                &request.session_id,
                &request.profile_id,
            ));
        }
        let transition_actor = request.transition_actor.as_deref().unwrap_or("user");
        if !matches!(transition_actor, "user" | "backend" | "model") {
            return Err(scoped_error(
                kinds::GOAL_INVALID_STATE,
                "unsupported goal transition actor",
                &request.session_id,
                &request.profile_id,
            ));
        }
        if request
            .token_budget
            .is_some_and(|token_budget| token_budget > GOAL_MAX_TOKEN_BUDGET)
        {
            return Err(scoped_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "goal token budget exceeds backend policy limit",
                &request.session_id,
                &request.profile_id,
            ));
        }
        // Zero-budget consistency (codex LOW): a token_budget of 0 is NOT
        // "unlimited" — `RuntimeBudget::is_exhausted()` (used >= max) and
        // `goal_total_continuation_budget` both treat 0 as immediately
        // exhausted, and `GOAL_DEFAULT_TOKEN_BUDGET` is a finite 2M, so the
        // code's single intended meaning of 0 is "no runnable budget". An
        // `active`/`Running` goal that can never fire is a contradiction, so
        // reject 0 at set time rather than admit that state. This also keeps
        // the over-budget guards below well-defined (budget > 0 everywhere).
        if request.token_budget == Some(0) {
            return Err(scoped_error(
                kinds::GOAL_INVALID_STATE,
                "goal token budget must be greater than zero",
                &request.session_id,
                &request.profile_id,
            ));
        }
        let now = now_ms();
        // #1666 residue — resolve the wire session id to its cwd-scoped store
        // identity BEFORE touching `state.goals`, so a goal set in folder A is
        // stored under a key distinct from folder B's even though both reuse
        // the same wire key. Every store op below (get/insert, continuation
        // enqueue, wrap-up enqueue, persistence) uses `key`; the wire
        // `request.session_id` is kept only for the wire-facing response /
        // error payloads. Resolved before the state lock (separate scope lock).
        let key = self.scoped_goal_key(&request.session_id);
        let mut state = self.state();
        // Fix A: an over-budget mutation that would leave the goal `active`
        // must instead flip it to `budget_limited` and emit the wrap-up. We
        // stage the wrap-up prompt here and enqueue it AFTER the mutable
        // `goal` borrow ends (the wrap-up enqueue needs `&mut state`).
        let mut pending_wrap_up: Option<String> = None;
        // #1975 — a USER/backend replace of a COMPLETE goal must mint a FRESH
        // goal_id with zeroed counters, exactly as `model_create_goal`'s Fix B
        // does for the model path. Reusing the finished record carries its old
        // goal_id + spent `tokens_used` into the new budget (a fresh 300K budget
        // "born 85% spent") and lands new activity in the OLD goal's ledger file,
        // whose complete-protection then rejects the active-state refreshes.
        // Dropping the terminal record here forces the create branch below.
        // `clear_goal` already removes its record, so `complete` is the only
        // terminal state that can reach the update branch; a requested `complete`
        // status keeps an idempotent re-complete in place; the profile match
        // preserves the update branch's cross-profile guard (which still fires
        // for a mismatched profile because we only remove on a match).
        if requested_status != Some("complete")
            && state.goals.get(&key).is_some_and(|g| {
                Self::goal_status_is_terminal(&g.status) && g.profile_id == request.profile_id
            })
        {
            state.goals.remove(&key);
        }
        let goal = if let Some(goal) = state.goals.get_mut(&key) {
            if goal.profile_id != request.profile_id {
                return Err(scoped_error(
                    kinds::GOAL_UNAVAILABLE,
                    "goal is outside the requested profile scope",
                    &request.session_id,
                    &request.profile_id,
                ));
            }
            // #1935 codex round 7 — ATOMIC model-create admission.
            // `model_create_goal` checks "no unfinished goal exists" (and
            // drops a completed record) under ONE lock, but delegates the
            // create to this method, which RE-locks: two parallel model
            // creates could both pass that pre-check, and the loser landed
            // HERE — the update branch — silently overwriting the winner's
            // freshly-created objective. `transition_actor == "model"` is
            // produced only by the model-create path (or a wire caller
            // explicitly claiming model intent), so enforce the same
            // precondition under the admission lock itself: a model create
            // must never mutate an unfinished goal. User/backend replace
            // semantics are unchanged.
            if transition_actor == "model" && goal.status != "complete" {
                return Err(scoped_error(
                    kinds::GOAL_INVALID_STATE,
                    "cannot create a new goal because this session has an unfinished goal; \
                     complete or clear the existing goal first",
                    &request.session_id,
                    &request.profile_id,
                ));
            }
            let prior_status = goal.status.clone();
            // Over-budget re-activation guard (mini5 durable-ledger seq-454):
            // a goal that has already spent its entire token budget must NOT
            // flip back to `active` — otherwise the roster reads it as
            // "orchestrating" on an idle session and `budget_limited` silently
            // becomes `active` again while still over budget. The ONLY
            // legitimate resume is the user raising the budget above what has
            // already been spent, so we evaluate against the EFFECTIVE budget
            // (the update the caller is asking for, or the current budget when
            // unchanged) and reject only a transition INTO `active` from a
            // non-active state. Validate before mutating so a rejected request
            // leaves the goal untouched.
            let effective_budget = request.token_budget.unwrap_or(goal.token_budget);
            let reactivating = requested_status == Some("active") && prior_status != "active";
            if reactivating && effective_budget > 0 && goal.tokens_used >= effective_budget {
                return Err(scoped_error(
                    kinds::AUTONOMY_QUOTA_EXCEEDED,
                    "cannot re-activate a goal that has exhausted its token budget; \
                     resume by raising the token budget above the tokens already used",
                    &request.session_id,
                    &request.profile_id,
                ));
            }
            // #1935 codex round 4 (ABA) — every user-path mutation of an
            // existing goal bumps the revision, even when the submitted
            // objective/status text equals the current values: an
            // edit-away-and-back (X→Y→X) between a verifier snapshot and its
            // verdict must leave evidence, or the stale Done verdict would
            // complete the replacement (issue #1975's user-path ABA). Pure
            // accounting never bumps — see the field doc.
            goal.revision = goal.revision.wrapping_add(1);
            goal.objective = objective.to_owned();
            if let Some(status) = requested_status {
                goal.status = status.to_owned();
            }
            if let Some(token_budget) = request.token_budget {
                goal.token_budget = token_budget;
            }
            goal.updated_at_ms = now;
            // #979 / M15-C2 — re-activating a goal (paused/budget_limited
            // → active) must clear the wrap-up flag so a re-budgeted goal
            // can fire a fresh exhaustion wrap-up; without this the new
            // active window silently never emits its summary turn.
            if goal.status == "active" && prior_status != "active" {
                goal.wrap_up_emitted = false;
                // #1935 codex round 4 — new wrap-up GENERATION: the previous
                // generation's wrap-up may have been durably tombstoned
                // (refused at drain while paused/blocked). The next remint
                // must carry a fresh dedupe key
                // (`…/wrap_up/<profile>/<goal_id>/<gen>`), or the tombstone
                // outranks the remint's Queued event on supervisor replay and
                // the re-budgeted goal can never wrap up again.
                goal.wrap_up_generation = goal.wrap_up_generation.wrapping_add(1);
                // Re-activation forgives the failure streak (#1693) —
                // the user explicitly asked for another attempt. The #26b
                // no-progress streak forgives with it (same rationale).
                goal.consecutive_failed_turns = 0;
                goal.no_progress_turns = 0;
                if goal.tokens_used < goal.token_budget {
                    // user-driven re-activation also restarts the
                    // sliding rate-limit window so the prior burst
                    // does not penalize a freshly-budgeted goal.
                    goal.rate_window_start_ms = now;
                    goal.rate_window_count = 0;
                }
            }
            // Fix A (codex HIGH): enforce the over-budget invariant on EVERY
            // mutation of an existing goal, not just non-active → active. The
            // reactivation guard above only rejects a transition INTO active;
            // an ALREADY-active goal could still be left `active` here after
            // the user lowers its budget below tokens already used (status
            // "active" or omitted), persisting as `Running` and emitting no
            // wrap-up — recreating "orchestrating while idle". If the resulting
            // record would be active but has spent its (possibly just-lowered)
            // budget, flip it to `budget_limited` and enqueue the wrap-up, the
            // same terminal the post-turn accountant reaches.
            if goal.status == "active"
                && goal.token_budget > 0
                && goal.tokens_used >= goal.token_budget
            {
                goal.status = "budget_limited".to_owned();
                if !goal.wrap_up_emitted {
                    goal.wrap_up_emitted = true;
                    pending_wrap_up = Some(goal_budget_wrap_up_prompt(
                        &goal.goal_id,
                        goal.tokens_used,
                        goal.token_budget,
                    ));
                }
            }
            goal.clone()
        } else {
            state.next_goal_seq += 1;
            let goal = AutonomyGoalRecord {
                profile_id: request.profile_id.clone(),
                goal_id: format!("goal_{:02}", state.next_goal_seq),
                objective: objective.to_owned(),
                status: requested_status.unwrap_or("active").to_owned(),
                token_budget: request.token_budget.unwrap_or(GOAL_DEFAULT_TOKEN_BUDGET),
                tokens_used: 0,
                time_used_seconds: 0,
                ledger_additive_tokens: 0,
                ledger_additive_time_seconds: 0,
                created_at_ms: now,
                updated_at_ms: now,
                continuations_used: 0,
                last_continued_at_ms: 0,
                rate_window_start_ms: now,
                rate_window_count: 0,
                wrap_up_emitted: false,
                consecutive_failed_turns: 0,
                no_progress_turns: 0,
                // PR 5a — no fleet/root until a live goal turn stashes the root
                // and the keeper's `goal_plan` decomposes onto a fleet.
                fleet_id: None,
                controller_workspace_root: None,
                controller_workspace_has_runtime_hint: None,
                // #1935 round 4 — fresh records start at revision 0 / wrap-up
                // generation 0; every user-path mutation bumps `revision`.
                revision: 0,
                wrap_up_generation: 0,
            };
            state.goals.insert(key.clone(), goal.clone());
            goal
        };
        if goal.status == "active" {
            enqueue_goal_continuation(&mut state, &key, &request.profile_id, &goal);
        }
        // Fix A: if the mutation crossed the goal over its budget, enqueue the
        // one-shot wrap-up now that the mutable `goal` borrow is released. The
        // goal is `budget_limited` here, so the active-continuation branch
        // above did NOT fire — the only queued turn is this summarize-and-stop.
        if let Some(prompt) = pending_wrap_up {
            enqueue_goal_wrap_up(&mut state, &key, &goal, prompt, SystemTime::now());
        }
        persist_goal_state(&state, &key, &goal, false);
        // #1959 (codex #1) — stamp the generation so a user-set goal update
        // participates in the send guard's ordering (it is durable, so an
        // unstamped one could persist a clear->stale-update inversion).
        // #2065: watermark identity = the scoped key this set stored under.
        let generation = next_goal_event_generation(&mut state, &key);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": autonomy_goal_json(&goal),
            "generation": generation,
            "transition_actor": transition_actor
        }))
    }

    fn clear_goal(&self, request: GoalSessionRequest) -> Result<Value, RpcError> {
        // #1973 fix B — shared body; no ledger dir on this legacy entry point.
        self.clear_goal_impl(request, None)
    }

    fn operator_transition_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        goal_id: &str,
        action: &str,
        reason: &str,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        let goal = self
            .operator_transition_goal(
                &request.session_id,
                &request.profile_id,
                Some(goal_id),
                action,
                reason,
                ledger_data_dir,
            )
            .map_err(|message| {
                autonomy_error(
                    kinds::GOAL_UNAVAILABLE,
                    message,
                    Some(&request.session_id),
                    Some(&request.profile_id),
                    Some(("goal_id", goal_id)),
                )
            })?;
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "goal": goal,
            "transition_actor": "operator"
        }))
    }

    fn clear_goal_with_ledger_sync(
        &self,
        request: GoalSessionRequest,
        ledger_data_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        self.clear_goal_impl(request, ledger_data_dir)
    }

    fn create_loop(&self, request: LoopCreateRequest) -> Result<Value, RpcError> {
        let parsed = parse_loop_create(&request)?;
        let now = now_ms();
        let mut state = self.state();
        let active_count = state
            .loops
            .values()
            .filter(|loop_record| {
                loop_record.session_id == request.session_id
                    && loop_record.profile_id == request.profile_id
                    && loop_record.status != "deleted"
            })
            .count();
        if active_count >= MAX_LOOPS_PER_SESSION {
            return Err(scoped_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "session has reached the backend loop limit",
                &request.session_id,
                &request.profile_id,
            ));
        }
        state.next_loop_seq += 1;
        let loop_record = AutonomyLoopRecord {
            loop_id: format!("loop_{:02}", state.next_loop_seq),
            session_id: request.session_id.clone(),
            profile_id: request.profile_id.clone(),
            prompt: parsed.prompt,
            mode: parsed.mode,
            interval_seconds: parsed.interval_seconds,
            status: "active".into(),
            // A fresh loop MUST carry a schedule cue or the due-scan never
            // visits it. Fixed loops schedule now+interval (unchanged).
            // Self-paced and maintenance loops previously started at
            // `next_run_at_ms: None`, which the due-scan skips forever — so
            // `/loop <prompt>` and bare `/loop` NEVER fired without a manual
            // `loop/fire_now` (the model can only pick its
            // `<<loop-next-in: …>>` delay after a first fire that never
            // came). Give them the default self-paced delay as an initial
            // cue: schedulable, model-paced thereafter. (Deliberately NOT
            // due-now — a due-now first fire races a client that also seeds
            // with `loop/fire_now`, enqueuing two first turns; the spec's
            // "immediately fires once" is a separate follow-up that should
            // enqueue the first fire from `create` itself.)
            next_run_at_ms: parsed
                .interval_seconds
                .and_then(|seconds| {
                    i64::try_from(seconds)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                })
                .or_else(|| {
                    i64::try_from(SELF_PACED_DEFAULT_DELAY_SECONDS)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(1_000))
                })
                .and_then(|delay_ms| now.checked_add(delay_ms)),
            last_run_at_ms: None,
            expires_at_ms: now + LOOP_MAX_AGE_DAYS * 24 * 60 * 60 * 1_000,
            created_at_ms: now,
            updated_at_ms: now,
            // #1130 — fresh loop has zero fires consumed.
            fires_used: 0,
        };
        state
            .loops
            .insert(loop_record.loop_id.clone(), loop_record.clone());
        persist_loop_state(&state, &loop_record);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "loop_id": loop_record.loop_id,
            "loop": autonomy_loop_json(&loop_record),
            "ok": true,
            "status": loop_record.status,
            "created": true,
            "fire": {
                "queued": false,
                "reason": "waiting_for_schedule",
                "message": "loop created; it will queue a master continuation when due or when loop/fire_now is called"
            }
        }))
    }

    fn list_loops(&self, request: LoopListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let loops = state
            .loops
            .values()
            .filter(|loop_record| loop_record.status != "deleted")
            .filter(|loop_record| loop_record.profile_id == request.profile_id)
            .filter(|loop_record| {
                request.session_id.as_ref().is_none_or(|session_id| {
                    session_controls_target(session_id, &loop_record.session_id)
                })
            })
            .map(autonomy_loop_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "loops": loops
        }))
    }

    fn control_loop(&self, request: LoopControlRequest) -> Result<Value, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        // Cloned before the &mut borrow of `state.loops` below.
        let cron_service = state.cron_service.clone();
        let Some(loop_record) = state.loops.get_mut(&request.loop_id) else {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("loop_id", request.loop_id.as_str())),
            ));
        };
        ensure_loop_scope(
            loop_record,
            request.session_id.as_ref(),
            &request.profile_id,
        )?;
        if loop_record.status == "deleted" {
            return Err(autonomy_error(
                kinds::LOOP_NOT_FOUND,
                "loop not found",
                request
                    .session_id
                    .as_ref()
                    .or(Some(&loop_record.session_id)),
                Some(&request.profile_id),
                Some(("loop_id", loop_record.loop_id.as_str())),
            ));
        }
        let now = now_ms();
        match request.kind {
            LoopControlKind::Delete => {
                loop_record.status = "deleted".into();
                loop_record.updated_at_ms = now;
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                // Reap the cron jobs this loop created. Without it they keep
                // firing forever with nothing left that wants them, and — since
                // an agent job costs a model turn per fire — a 5s schedule bills
                // 17k turns a day to answer a message no one reads.
                //
                // Reaped ids are reported so a client can say what went with the
                // loop rather than silently deleting the user's schedules.
                let reaped = cron_service
                    .as_ref()
                    .map(|svc| svc.remove_jobs_for_loop(&request.loop_id))
                    .unwrap_or_default();
                if !reaped.is_empty() {
                    tracing::info!(
                        loop_id = %request.loop_id,
                        count = reaped.len(),
                        "reaped cron jobs belonging to deleted loop"
                    );
                }
                Ok(json!({
                    "loop_id": loop_record.loop_id,
                    "session_id": loop_record.session_id,
                    "deleted": true,
                    "ok": true,
                    "status": loop_record.status,
                    "reaped_cron_job_ids": reaped,
                    "loop": autonomy_loop_json(loop_record)
                }))
            }
            LoopControlKind::Pause | LoopControlKind::Resume => {
                if matches!(request.kind, LoopControlKind::Pause) {
                    loop_record.status = "paused".into();
                } else {
                    loop_record.status = "active".into();
                    // Re-arm the schedule if it was cleared. A self-paced /
                    // maintenance loop paused between its due-fire (which sets
                    // `next_run_at_ms = None`, agent_orchestrator ~3046) and the
                    // continuation that would re-stamp it (`apply_self_paced_
                    // response`) is left with `next_run_at_ms = None` — and BOTH
                    // due-scans (`due_loop_targets_with_filter` and
                    // `enqueue_due_loop_continuations`) skip a `None` next-run
                    // forever, so the resumed loop would never fire again.
                    // Re-arm to `now + interval` (or `now`, due immediately, for a
                    // pure self-paced loop with no interval) so resume always
                    // yields a schedulable loop. A still-valid future next-run is
                    // left untouched — resume respects the existing schedule.
                    if loop_record.next_run_at_ms.is_none() {
                        loop_record.next_run_at_ms = Some(
                            loop_record
                                .interval_seconds
                                .and_then(|seconds| next_loop_run_at(now, seconds))
                                .unwrap_or(now),
                        );
                    }
                }
                loop_record.updated_at_ms = now;
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                Ok(json!({
                    "session_id": loop_record.session_id,
                    "loop_id": loop_record.loop_id,
                    "loop": autonomy_loop_json(loop_record),
                    "ok": true,
                    "status": loop_record.status
                }))
            }
            LoopControlKind::FireNow => {
                // #977 Bullets 1–3: route every fire-now through
                // `LoopRuntime::decide_fire`. FireNow is a manual user
                // gesture, so slash commands are authorized "now"; the
                // runtime still enforces pause/delete/budget/slash-policy
                // gates and surfaces the denial reason on the wire.
                let runtime = loop_runtime_view(loop_record);
                let fire_context = LoopFireContext::idle()
                    .with_slash_authorization(SlashCommandAuthorization::authorized_now());
                let decision =
                    runtime.decide_fire(SystemTime::now(), LoopFireTrigger::FireNow, fire_context);
                match decision {
                    LoopFireDecision::Denied(reason) | LoopFireDecision::Exhausted { reason } => {
                        return Err(loop_runtime_denied_error(loop_record, &reason));
                    }
                    LoopFireDecision::WaitUntil(wait) => {
                        return Err(loop_runtime_wait_error(loop_record, &wait));
                    }
                    LoopFireDecision::Fire(_plan) => {}
                }

                // Bullet 3: resolve maintenance prompts at fire time —
                // the persisted record may carry the stale create-time
                // string, but the operator's `.octos/loop.md` is the
                // source of truth for each individual fire.
                let (resolved_prompt, prompt_source_label) =
                    if matches!(runtime.invocation, LoopInvocation::MaintenancePrompt) {
                        let resolution = resolve_maintenance_prompt_at_fire_time();
                        (
                            resolution.prompt,
                            maintenance_prompt_source_label(resolution.source),
                        )
                    } else {
                        (loop_record.prompt.clone(), "record")
                    };

                let session_id = loop_record.session_id.clone();
                let profile_id = loop_record.profile_id.clone();
                let loop_id = loop_record.loop_id.clone();
                let interval_seconds = loop_record.interval_seconds;
                loop_record.last_run_at_ms = Some(now);
                loop_record.next_run_at_ms =
                    interval_seconds.and_then(|seconds| next_loop_run_at(now, seconds));
                loop_record.updated_at_ms = now;
                // Persist the schedule-side timestamp updates regardless
                // of enqueue outcome (we still attempted a fire).
                persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);

                let continuation = MasterContinuationRequest::new(
                    "coding-autonomy",
                    session_id.to_string(),
                    profile_id.clone(),
                    MasterContinuationReason::LoopFire,
                    SystemTime::now(),
                )
                .with_loop_id(loop_id.clone())
                // Identity-only dedupe key SHARED with the scheduled
                // due-tick enqueue (`enqueue_due_loop_continuations`).
                // The auto-derived key folds metadata in, and the two
                // paths' metadata differs (`scheduled_for_ms`,
                // resolved-vs-record maintenance prompt), so a manual
                // fire_now racing the tick used to enqueue a SECOND
                // LoopFire for the same due moment. With the shared
                // key the later path collapses as a Duplicate while a
                // fire is pending.
                .with_dedupe_key(loop_fire_dedupe_key(
                    "coding-autonomy",
                    &profile_id,
                    &loop_id,
                ))
                .with_metadata("prompt", resolved_prompt)
                .with_metadata("prompt_source", prompt_source_label);
                let outcome = enqueue_and_persist_continuation(&mut state, continuation);
                // #1138 codex P2 follow-up to #1130: only count the
                // fire toward the persisted `fires_used` budget when a
                // NEW continuation was actually queued. `Duplicate`
                // outcomes mean the prior continuation is still
                // pending — a retry/spam should NOT burn the safety
                // budget, otherwise users can exhaust a loop early by
                // repeatedly clicking `fire_now` while a fire is in
                // flight. `saturating_add` defends against a corrupt
                // snapshot restore.
                let newly_queued = matches!(outcome, MasterContinuationEnqueueOutcome::Queued(_));
                if newly_queued {
                    let loop_record = state
                        .loops
                        .get_mut(&loop_id)
                        .expect("loop record still present");
                    loop_record.fires_used = loop_record.fires_used.saturating_add(1);
                    persist_loop_state_with_store(supervisor_store.as_ref(), loop_record);
                }
                let loop_json = state
                    .loops
                    .get(&loop_id)
                    .map(autonomy_loop_json)
                    .unwrap_or(Value::Null);
                let fire = master_continuation_enqueue_json(outcome);

                Ok(json!({
                    "session_id": session_id,
                    "profile_id": profile_id,
                    "loop_id": loop_id,
                    "loop": loop_json,
                    "ok": true,
                    "status": "queued",
                    "fire": fire
                }))
            }
        }
    }

    /// #1977 — create one monitor: validate the spec (typed
    /// `monitor_invalid_spec` on rejection), enforce the per-session
    /// quota, persist the record, and return the `monitor` snapshot. The
    /// watcher process is NOT spawned here — the global drain's reconcile
    /// pass arms it within one tick (the same pass that re-arms at boot),
    /// so create works identically with or without a live tokio context.
    fn create_monitor(&self, request: MonitorCreateRequest) -> Result<Value, RpcError> {
        if let Err(err) = request.spec.validate() {
            return Err(scoped_error(
                kinds::MONITOR_INVALID_SPEC,
                err.to_string(),
                &request.session_id,
                &request.profile_id,
            ));
        }
        let now = now_ms();
        let mut state = self.state();
        let active_count = state
            .monitors
            .values()
            .filter(|record| {
                record.session_id == request.session_id
                    && record.profile_id == request.profile_id
                    && record.status != "deleted"
            })
            .count();
        if active_count >= MAX_MONITORS_PER_SESSION {
            return Err(scoped_error(
                kinds::AUTONOMY_QUOTA_EXCEEDED,
                "session has reached the backend monitor limit",
                &request.session_id,
                &request.profile_id,
            ));
        }
        state.next_monitor_seq += 1;
        let spec = request.spec;
        let expires_at_ms = if spec.persistent {
            None
        } else {
            let timeout_secs = spec
                .timeout_secs
                .unwrap_or(crate::autonomy::monitor_runtime::MONITOR_DEFAULT_TIMEOUT_SECS);
            i64::try_from(timeout_secs)
                .ok()
                .and_then(|secs| secs.checked_mul(1_000))
                .and_then(|delay_ms| now.checked_add(delay_ms))
        };
        let record = AutonomyMonitorRecord {
            monitor_id: format!("monitor_{:02}", state.next_monitor_seq),
            session_id: request.session_id.clone(),
            profile_id: request.profile_id.clone(),
            name: spec.name.trim().to_owned(),
            argv: spec.argv,
            filter_regex: spec.filter_regex,
            mode: spec.mode.as_str().to_owned(),
            interval_seconds: spec.mode.interval_secs(),
            batch_ms: spec.batch_ms,
            max_events_per_hour: spec.max_events_per_hour,
            persistent: spec.persistent,
            status: "active".into(),
            pause_reason: None,
            goal_id: spec.goal_id,
            cwd: spec
                .cwd
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            data_dir: request
                .data_dir
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            last_emit_hash: None,
            rate_window_start_ms: 0,
            rate_window_count: 0,
            last_fired_at_ms: None,
            fires_used: 0,
            expires_at_ms,
            created_at_ms: now,
            updated_at_ms: now,
        };
        state
            .monitors
            .insert(record.monitor_id.clone(), record.clone());
        persist_monitor_state(&state, &record);
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "monitor_id": record.monitor_id,
            "monitor": autonomy_monitor_json(&record),
            "ok": true,
            "status": record.status,
            "created": true,
        }))
    }

    fn list_monitors(&self, request: MonitorListRequest) -> Result<Value, RpcError> {
        let state = self.state();
        let mut monitors: Vec<&AutonomyMonitorRecord> = state
            .monitors
            .values()
            .filter(|record| record.status != "deleted")
            .filter(|record| record.profile_id == request.profile_id)
            .filter(|record| {
                request.session_id.as_ref().is_none_or(|session_id| {
                    session_controls_target(session_id, &record.session_id)
                })
            })
            .collect();
        monitors.sort_by(|a, b| a.monitor_id.cmp(&b.monitor_id));
        let monitors: Vec<Value> = monitors.into_iter().map(autonomy_monitor_json).collect();
        Ok(json!({
            "session_id": request.session_id,
            "profile_id": request.profile_id,
            "monitors": monitors
        }))
    }

    fn control_monitor(&self, request: MonitorControlRequest) -> Result<Value, RpcError> {
        let mut state = self.state();
        let supervisor_store = state.supervisor_store.clone();
        let Some(record) = state.monitors.get_mut(&request.monitor_id) else {
            return Err(autonomy_error(
                kinds::MONITOR_NOT_FOUND,
                "monitor not found",
                request.session_id.as_ref(),
                Some(&request.profile_id),
                Some(("monitor_id", request.monitor_id.as_str())),
            ));
        };
        ensure_monitor_scope(record, request.session_id.as_ref(), &request.profile_id)?;
        if record.status == "deleted" {
            return Err(autonomy_error(
                kinds::MONITOR_NOT_FOUND,
                "monitor not found",
                request.session_id.as_ref().or(Some(&record.session_id)),
                Some(&request.profile_id),
                Some(("monitor_id", record.monitor_id.as_str())),
            ));
        }
        let now = now_ms();
        match request.kind {
            MonitorControlKind::Pause => {
                record.status = "paused".into();
                record.pause_reason = Some("user".into());
            }
            MonitorControlKind::Resume => {
                // #2367 — a past deadline must never be re-armed: resume used
                // to flip the record back to `active` with `expires_at_ms`
                // still in the past, so the next reconcile pass re-expired it
                // seconds later and the caller had already seen `ok: true`.
                // The deadline, not the status, is what matters — only
                // `active` records are swept to `expired`, so a monitor
                // paused before its deadline keeps the stale deadline and
                // resume is the one door back to `active`. Persistent
                // monitors have no deadline and resume freely.
                if record.expires_at_ms.is_some_and(|at| at <= now) {
                    return Err(autonomy_error(
                        kinds::MONITOR_INVALID_STATE,
                        format!(
                            "monitor `{}` ({}) expired and cannot be resumed; \
                             re-create it if the watch is still needed",
                            record.name, record.monitor_id
                        ),
                        request.session_id.as_ref().or(Some(&record.session_id)),
                        Some(&request.profile_id),
                        Some(("monitor_id", record.monitor_id.as_str())),
                    ));
                }
                record.status = "active".into();
                record.pause_reason = None;
                // A resumed (possibly flooded) monitor restarts its flood
                // window fresh — the pause itself already throttled it.
                record.rate_window_start_ms = now;
                record.rate_window_count = 0;
            }
            MonitorControlKind::Delete => {
                record.status = "deleted".into();
            }
        }
        record.updated_at_ms = now;
        persist_monitor_state_with_store(supervisor_store.as_ref(), record);
        let deleted = request.kind == MonitorControlKind::Delete;
        let response = json!({
            "session_id": record.session_id,
            "profile_id": record.profile_id,
            "monitor_id": record.monitor_id,
            "monitor": autonomy_monitor_json(record),
            "ok": true,
            "status": record.status,
            "deleted": deleted,
        });
        // The watcher process (if armed) is torn down by the next
        // reconcile pass, which converges the live watcher set onto the
        // `status == "active"` subset.
        Ok(response)
    }
}

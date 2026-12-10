//! Background tasks as a gateway session reports them: the store that answers
//! task queries, the form a task takes in a response, and the sinks that carry
//! task status changes to the session's actor.

use super::*;

/// Shared lookup table for session-scoped background task supervisors.
#[derive(Default, Clone)]
pub struct SessionTaskQueryStore {
    /// Per-session list of registered supervisors, oldest-first. A session
    /// accumulates more than one when a long-running `spawn_only` task spawned
    /// in an earlier turn is still live (its worker holds that turn's
    /// supervisor alive via `Arc<ToolRegistry>`) while a later turn registers a
    /// fresh supervisor — `ToolRegistry::snapshot_excluding` builds a NEW
    /// `TaskSupervisor` per turn. Keeping all live ones (rather than
    /// overwriting) lets `cancel_task` reach the supervisor whose cancel token
    /// the live worker actually polls; cancelling through a later turn's
    /// supervisor would only fire a useless fresh token.
    supervisors: Arc<StdMutex<HashMap<String, Vec<SessionTaskQueryEntry>>>>,
}

pub(super) struct SessionTaskQueryEntry {
    supervisor: Weak<TaskSupervisor>,
    data_dir: PathBuf,
}

pub(super) fn task_response_path(data_dir: &Path, path: &str) -> String {
    octos_bus::file_handle::encode_profile_file_handle(data_dir, Path::new(path))
        .unwrap_or_else(|| path.to_string())
}

pub(super) fn task_runtime_detail_for_response(
    detail: Option<&str>,
) -> (serde_json::Value, Option<String>, Option<String>) {
    let runtime_detail = match detail {
        Some(detail) => serde_json::from_str(detail)
            .unwrap_or_else(|_| serde_json::Value::String(detail.to_string())),
        None => serde_json::Value::Null,
    };
    let workflow_kind = runtime_detail
        .get("workflow_kind")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);
    let current_phase = runtime_detail
        .get("current_phase")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned);
    (runtime_detail, workflow_kind, current_phase)
}

pub(super) fn sanitize_task_for_response(
    data_dir: &Path,
    task: &octos_agent::BackgroundTask,
) -> serde_json::Value {
    let (runtime_detail, workflow_kind, current_phase) =
        task_runtime_detail_for_response(task.runtime_detail.as_deref());
    serde_json::json!({
        "id": task.id,
        "tool_name": task.tool_name,
        "tool_call_id": task.tool_call_id,
        "parent_session_key": task.parent_session_key,
        "child_session_key": task.child_session_key,
        "status": task.status,
        "lifecycle_state": task.lifecycle_state(),
        "started_at": task.started_at,
        "updated_at": task.updated_at,
        "completed_at": task.completed_at,
        "runtime_state": task.runtime_state,
        "runtime_detail": runtime_detail,
        "workflow_kind": workflow_kind,
        "current_phase": current_phase,
        "child_terminal_state": task.child_terminal_state,
        "child_join_state": task.child_join_state,
        "child_joined_at": task.child_joined_at,
        "child_failure_action": task.child_failure_action,
        // #966 / M13-B — surface the new BackgroundTask projection
        // fields. Each is Option-typed; absent values serialize as
        // null, which the AppUI TaskListProjection treats as None
        // (its fields use `#[serde(default)]`). Existing snapshots
        // without these fields surface as null/None, so the wire
        // shape stays backwards-compatible.
        "source": task.source,
        "role": task.role,
        "summary": task.summary,
        "artifact_count": task.artifact_count,
        "runtime_policy_stamp": task.runtime_policy_stamp,
        "output_files": task.output_files.iter().map(|path| task_response_path(data_dir, path)).collect::<Vec<_>>(),
        "error": task.error,
        "session_key": task.session_key,
    })
}

// Install the actual gateway change/terminal sinks before persistence restore.
pub(super) fn install_gateway_task_status_sinks(
    supervisor: &TaskSupervisor,
    tx: mpsc::Sender<ActorMessage>,
    data_dir: PathBuf,
    orchestrator: InProcessAgentOrchestrator,
) {
    let change_runtime = orchestrator.clone();
    supervisor.set_on_change(move |task| {
        forward_task_status_to_actor_inbox(&change_runtime, &tx, &data_dir, task);
    });
    supervisor.set_on_terminal(move |event| {
        orchestrator.route_terminal_event_to_continuation_queue(event, None);
    });
}

/// Forward a `BackgroundTask` snapshot from the supervisor's
/// `set_on_change` callback into the session actor's bounded inbox.
///
/// **Terminal updates** (`completed` / `failed` / `cancelled`) MUST NOT
/// be dropped under inbox backpressure — dropping one leaves any SSE /
/// UI consumer stuck on `running` (M9 review finding #6). On try_send
/// failure the helper upgrades to a spawned `tx.send().await` bounded
/// by [`BACKGROUND_RESULT_ACK_TIMEOUT`] so the update is durable
/// through transient backpressure but does not pile up zombies if the
/// actor is permanently gone.
///
/// **Non-terminal updates** are coalesce-friendly (the next update
/// overwrites) and stay on the non-blocking `try_send` fast-path.
pub(super) fn forward_task_status_to_actor_inbox(
    orchestrator: &InProcessAgentOrchestrator,
    tx: &tokio::sync::mpsc::Sender<ActorMessage>,
    data_dir: &Path,
    task: &octos_agent::BackgroundTask,
) {
    // Channel/gateway SessionActor keys carry the profile
    // (`profile:channel:chat`), so the key-derived fallback inside
    // `upsert_background_task_agent` resolves the right profile here; the
    // AppUI/serve bare-key path threads its runtime profile explicitly
    // (see `forward_task_progress_to_channel`).
    if let Err(error) = orchestrator.upsert_background_task_agent(task, None) {
        // This observer mirrors an existing source task. Report failure while
        // still forwarding that task's truthful status to its owning actor.
        tracing::warn!(task_id = %task.id, error = %error.message,
            "background task mirror admission failed");
    }

    let task_json = sanitize_task_for_response(data_dir, task);
    let Ok(json) = serde_json::to_string(&task_json) else {
        return;
    };
    let msg = ActorMessage::TaskStatusChanged { task_json: json };
    let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) = tx.try_send(msg) else {
        // Either Ok (delivered) or Closed (actor gone — nothing to deliver to).
        return;
    };
    counter!(
        "session_actor.task_status.try_send.full",
        "terminal" => task.status.is_terminal().to_string()
    )
    .increment(1);
    if !task.status.is_terminal() {
        return;
    }
    let durable_tx = tx.clone();
    let task_id = task.id.clone();
    let lifecycle = task.lifecycle_state();
    tokio::spawn(async move {
        match tokio::time::timeout(BACKGROUND_RESULT_ACK_TIMEOUT, durable_tx.send(msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(_send_err)) => {
                tracing::debug!(
                    target: "octos::session_actor",
                    %task_id,
                    ?lifecycle,
                    "terminal task_status_changed dropped: actor inbox closed"
                );
            }
            Err(_elapsed) => {
                counter!("session_actor.task_status.timeout.terminal").increment(1);
                tracing::warn!(
                    target: "octos::session_actor",
                    %task_id,
                    ?lifecycle,
                    timeout_ms = BACKGROUND_RESULT_ACK_TIMEOUT.as_millis() as u64,
                    "terminal task_status_changed timed out under sustained backpressure"
                );
            }
        }
    });
}

impl SessionTaskQueryStore {
    pub fn register(
        &self,
        session_key: &SessionKey,
        supervisor: &Arc<TaskSupervisor>,
        data_dir: &Path,
    ) {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard.entry(session_key.to_string()).or_default();
        // Drop entries whose supervisor has been dropped (its turn ended with
        // no live task holding it), then dedup: if this exact supervisor is
        // already registered, just refresh its data_dir. Otherwise append at
        // the end so the per-session order stays oldest-first — `cancel_task`
        // scans oldest-first to prefer the supervisor the live worker polls.
        entries.retain(|entry| entry.supervisor.strong_count() > 0);
        for entry in entries.iter_mut() {
            if let Some(existing) = entry.supervisor.upgrade() {
                if Arc::ptr_eq(&existing, supervisor) {
                    entry.data_dir = data_dir.to_path_buf();
                    return;
                }
            }
        }
        entries.push(SessionTaskQueryEntry {
            supervisor: Arc::downgrade(supervisor),
            data_dir: data_dir.to_path_buf(),
        });
    }

    /// Return every live supervisor + data dir registered for `session_key`,
    /// oldest-first, pruning entries whose `Arc<TaskSupervisor>` has dropped
    /// (and the session key entirely when none remain). A session has more
    /// than one when an earlier turn's supervisor is still alive — a live
    /// `spawn_only` worker holds it — alongside a later turn's fresh one.
    fn live_entries_for_session(&self, session_key: &str) -> Vec<(Arc<TaskSupervisor>, PathBuf)> {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = guard.get_mut(session_key) else {
            return Vec::new();
        };
        let mut live = Vec::new();
        entries.retain(|entry| match entry.supervisor.upgrade() {
            Some(supervisor) => {
                live.push((supervisor, entry.data_dir.clone()));
                true
            }
            None => false,
        });
        if entries.is_empty() {
            guard.remove(session_key);
        }
        live
    }

    /// Return the JSON task list for `session_key` and every reachable
    /// descendant session. The walk follows each task's
    /// [`octos_agent::BackgroundTask::child_session_key`] to the next
    /// supervisor (when one is registered and still alive) so that, e.g., a
    /// `run_pipeline` task running inside a child session shows up in its
    /// parent's `/api/sessions/:id/tasks` view. Without this, UIs cannot
    /// correlate the parent's rendered tool_call_id bubble with the actual
    /// child-session task.
    ///
    /// Traversal is breadth-first with a `visited` guard so cycles or
    /// duplicate child keys do not trigger redundant work. Auth/ownership
    /// checks happen at the API layer for the parent — descendants inherit
    /// access by virtue of being spawned from the authorized parent.
    pub fn query_json(&self, session_key: &str) -> serde_json::Value {
        serde_json::Value::Array(
            self.raw_tasks_for_session(session_key)
                .iter()
                .map(|(task, data_dir)| sanitize_task_for_response(data_dir, task))
                .collect(),
        )
    }

    /// C8 / GAP A: return the raw [`octos_agent::BackgroundTask`] snapshots for
    /// `session_key` (and every reachable descendant session), each paired with
    /// the owning supervisor's `data_dir` for path encoding. Mirrors
    /// [`Self::query_json`]'s breadth-first traversal but yields the raw task
    /// structs so the WS `session/open` handler can replay each one as a
    /// `task/updated` event through the SAME emission path live updates use
    /// (`background_task_to_progress_json`). A reconnecting / freshly-opening
    /// TUI starts with an empty `session.tasks` and only applies incremental
    /// updates, so without this replay the existing task list is invisible
    /// until the next live transition.
    pub fn raw_tasks_for_session(
        &self,
        session_key: &str,
    ) -> Vec<(octos_agent::BackgroundTask, PathBuf)> {
        let mut tasks: Vec<(octos_agent::BackgroundTask, PathBuf)> = Vec::new();
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        queue.push_back(session_key.to_string());
        visited.insert(session_key.to_string());

        let mut seen_task_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(current) = queue.pop_front() {
            // A session may have several live supervisors (an earlier-turn task
            // still running while a later turn registered a fresh supervisor);
            // walk them oldest-first and dedup by task id, since a restored
            // copy of the same task can surface in more than one supervisor.
            for (supervisor, data_dir) in self.live_entries_for_session(&current) {
                // Freshen stale cross-turn copies from the ledger first (codex
                // P2): a later supervisor's restored copy is frozen at restore
                // time, so a finished task could otherwise surface as running
                // once its owning supervisor drops. This feeds reconnect replay
                // and `query_json`.
                let _ = supervisor.refresh_from_persistence();
                for task in supervisor.get_tasks_for_session(&current) {
                    if !seen_task_ids.insert(task.id.clone()) {
                        continue;
                    }
                    if let Some(child_key) = task.child_session_key.as_deref() {
                        if visited.insert(child_key.to_string()) {
                            queue.push_back(child_key.to_string());
                        }
                    }
                    tasks.push((task, data_dir.clone()));
                }
            }
        }

        tasks
    }

    /// The live supervisor that owns `task_id` (pruning dropped ones).
    fn owning_supervisor(&self, task_id: &str) -> Option<Arc<TaskSupervisor>> {
        self.live_supervisors().into_iter().find(|supervisor| {
            // Freshen this task from the ledger first (codex P2): a stale
            // restored `Running` copy in a later supervisor must not accept a
            // cancel after the owning supervisor already drove it terminal —
            // `cancel` then correctly returns `AlreadyTerminal` — and a stale
            // cross-turn copy must not drive a relaunch off outdated state.
            let _ = supervisor.refresh_task_from_persistence(task_id);
            supervisor.get_task(task_id).is_some()
        })
    }

    /// M7.9 / W2: locate the supervisor owning `task_id` and forward
    /// `cancel(task_id)` to it. Returns `Ok(())` on success, mapping
    /// supervisor errors back to the typed [`TaskCancelError`] enum so
    /// the API layer can map them to HTTP status codes.
    ///
    /// Walks every live supervisor (pruning dropped ones) until it finds
    /// the task. When no supervisor knows about `task_id`, returns
    /// `Err(TaskCancelError::NotFound)`.
    pub fn cancel_task(&self, task_id: &str) -> Result<(), octos_agent::TaskCancelError> {
        self.owning_supervisor(task_id)
            .ok_or(octos_agent::TaskCancelError::NotFound)?
            .cancel(task_id)
    }

    /// M7.9 / W2: locate the supervisor owning `task_id` and forward
    /// `relaunch(task_id, opts)` to it. Returns `Ok(new_task_id)` on
    /// success.
    pub fn relaunch_task(
        &self,
        task_id: &str,
        opts: octos_agent::RelaunchOpts,
    ) -> Result<String, octos_agent::TaskRelaunchError> {
        self.owning_supervisor(task_id)
            .ok_or(octos_agent::TaskRelaunchError::NotFound)?
            .relaunch(task_id, opts)
    }

    /// Snapshot live supervisors, pruning dropped weak refs. Shared
    /// helper for `cancel_task` / `relaunch_task` /
    /// `mark_child_session_failed`.
    fn live_supervisors(&self) -> Vec<Arc<TaskSupervisor>> {
        let mut guard = self.supervisors.lock().unwrap_or_else(|e| e.into_inner());
        let mut alive = Vec::new();
        // Flatten every session's supervisor list, oldest-first within each
        // session, pruning dropped entries (and now-empty sessions).
        // Oldest-first matters for `cancel_task`: when a task spawned in an
        // earlier turn has a restored copy in a later turn's supervisor, the
        // earlier (live) supervisor must be tried first so cancel fires the
        // token the worker is actually polling.
        guard.retain(|_, entries| {
            entries.retain(|entry| match entry.supervisor.upgrade() {
                Some(supervisor) => {
                    alive.push(supervisor);
                    true
                }
                None => false,
            });
            !entries.is_empty()
        });
        alive
    }

    /// M8 fix-first item 8 (gap 3): mark the parent task that owns a
    /// child session as failed.
    ///
    /// When a child session refuses to resume because its worktree has
    /// disappeared, the in-memory transcript is cleared as a safety floor
    /// (M8.6 fix-first item 3) but the parent task that spawned this
    /// child is left in `Running`. Dashboards then show a stuck task that
    /// will never make progress. This method walks every registered
    /// supervisor, looking for a `BackgroundTask` whose
    /// `child_session_key` matches `child_session_key`, and calls
    /// [`TaskSupervisor::mark_failed`] on it. Returns `true` when a
    /// matching task was found and updated; `false` otherwise.
    pub fn mark_child_session_failed(&self, child_session_key: &str, error: &str) -> bool {
        for supervisor in self.live_supervisors() {
            for task in supervisor.get_all_tasks() {
                if task.child_session_key.as_deref() == Some(child_session_key) {
                    supervisor.mark_failed(&task.id, error.to_string());
                    return true;
                }
            }
        }
        false
    }
}

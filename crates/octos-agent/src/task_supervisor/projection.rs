use std::io::Seek;

use super::*;

// Session runtimes can be replaced while another connection still holds the old
// supervisor. Serialize projection edits across those instances in this server.
static PROJECTION_WRITER: Mutex<()> = Mutex::new(());

pub(super) struct ProjectedSuccessor<'a> {
    pub id: &'a str,
    pub metadata: Value,
    pub persist: &'a dyn Fn(&BackgroundTask) -> std::io::Result<()>,
}

impl TaskSupervisor {
    /// Register through normal fanout admission, committing the predecessor link
    /// and the complete queued child before notifying observers or starting work.
    pub fn register_projected_successor(
        &self,
        path: &std::path::Path,
        predecessor: &BackgroundTask,
        id: &str,
        metadata: Value,
        link: impl Fn(&BackgroundTask) -> std::io::Result<Value>,
    ) -> Result<String, RegisterTaskError> {
        let persist = |child: &BackgroundTask| {
            self.edit_persisted_projection(path, &predecessor.id, Some(child), |parent| {
                link(parent).map(Some)
            })?
            .ok_or_else(|| std::io::Error::other("predecessor no longer exists"))?;
            Ok(())
        };
        self.register_full_with_workspace(
            &predecessor.tool_name,
            &format!("skill-action:{id}"),
            predecessor.session_key.as_deref(),
            None,
            predecessor.tool_input.clone(),
            None,
            None,
            None,
            false,
            Some(ProjectedSuccessor {
                id,
                metadata,
                persist: &persist,
            }),
        )
    }

    /// Edit the latest durable projection without restoring task ownership or
    /// sweeping live workers. Returning None leaves the ledger and listeners alone.
    pub fn update_persisted_projection<E: From<std::io::Error>>(
        &self,
        path: &std::path::Path,
        id: &str,
        update: impl FnOnce(&BackgroundTask) -> Result<Option<Value>, E>,
    ) -> Result<Option<BackgroundTask>, E> {
        self.edit_persisted_projection(path, id, None, update)
    }

    fn edit_persisted_projection<E: From<std::io::Error>>(
        &self,
        path: &std::path::Path,
        id: &str,
        child: Option<&BackgroundTask>,
        update: impl FnOnce(&BackgroundTask) -> Result<Option<Value>, E>,
    ) -> Result<Option<BackgroundTask>, E> {
        let snapshot = {
            let _writer = PROJECTION_WRITER.lock().unwrap_or_else(|e| e.into_inner());
            // Read and append through one handle. A concurrent session removal
            // must never recreate the old ledger or append to its replacement.
            let mut file = match OpenOptions::new().read(true).append(true).open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            file.rewind()?;
            let mut persisted = Self::read_persisted_tasks(&file)?;
            if child.is_some_and(|child| persisted.contains_key(&child.id)) {
                return Err(std::io::Error::other("successor already exists").into());
            }
            let Some(mut task) = persisted.remove(id) else {
                return Ok(None);
            };
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(live) = tasks.get(id)
                && task_snapshot_advances(live, &task)
            {
                task = live.clone();
            }
            let Some(metadata) = update(&task)? else {
                return Ok(Some(task));
            };
            task.projection_metadata = Some(metadata);
            let successor = task
                .updated_at
                .checked_add_signed(chrono::Duration::nanoseconds(1))
                .ok_or_else(|| std::io::Error::other("task timestamp cannot advance"))?;
            task.updated_at = Utc::now().max(successor);
            let record = PersistedTaskRecord {
                schema_version: CURRENT_TASK_LEDGER_SCHEMA,
                task: task.clone(),
            };
            let mut row = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
            row.push(b'\n');
            if let Some(child) = child {
                // Start on a fresh line even after a torn append. If only the
                // first row survives, a new request finishes the reserved ID.
                row.insert(0, b'\n');
                serde_json::to_writer(
                    &mut row,
                    &PersistedTaskRecord {
                        schema_version: CURRENT_TASK_LEDGER_SCHEMA,
                        task: child.clone(),
                    },
                )
                .map_err(std::io::Error::other)?;
                row.push(b'\n');
            }
            file.write_all(&row)?;
            if child.is_some() {
                file.sync_data()?;
            }
            if let Some(live) = tasks.get_mut(id) {
                *live = task.clone();
            }
            task
        };
        self.notify_change(&snapshot);
        Ok(Some(snapshot))
    }
}

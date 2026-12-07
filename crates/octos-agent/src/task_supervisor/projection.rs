use std::io::Seek;

use super::*;

// Session runtimes can be replaced while another connection still holds the old
// supervisor. Serialize projection edits across those instances in this server.
static PROJECTION_WRITER: Mutex<()> = Mutex::new(());

impl TaskSupervisor {
    /// Edit the latest durable projection without restoring task ownership or
    /// sweeping live workers. Returning None leaves the ledger and listeners alone.
    pub fn update_persisted_projection<E: From<std::io::Error>>(
        &self,
        path: &std::path::Path,
        id: &str,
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
            let Some(mut task) = Self::read_persisted_tasks(&file)?.remove(id) else {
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
            file.write_all(&row)?;
            if let Some(live) = tasks.get_mut(id) {
                *live = task.clone();
            }
            task
        };
        self.notify_change(&snapshot);
        Ok(Some(snapshot))
    }
}

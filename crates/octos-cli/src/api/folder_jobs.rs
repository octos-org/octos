//! Workspace folder triggers share the cron UI and the session continuation queue.
//! Their checkpoints live separately so a downgraded scheduler cannot fire them as timers.
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use cap_primitives::fs::{open_ambient_dir, open_dir_nofollow, read_dir};
use chrono::{DateTime, Utc};
use octos_core::SessionKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::cron_panel::CronApplicationError as Error;
use super::ui_protocol_transport::session_workspace_root_for_profile;
use crate::autonomy::agent_orchestrator::{InProcessAgentOrchestrator, default_agent_orchestrator};

const STORE: &str = "folder-jobs.json";
const MAX_ENTRIES: usize = 512;
const BATCH: usize = 10;

#[derive(Serialize, Deserialize)]
pub(super) struct FolderJob {
    id: String,
    session: SessionKey,
    root: PathBuf,
    folder: String,
    prompt: String,
    enabled: bool,
    seen: BTreeSet<String>,
    pending: BTreeSet<String>,
    last_run: Option<DateTime<Utc>>,
    last_status: Option<String>,
    last_error: Option<String>,
}

impl FolderJob {
    fn row(&self) -> Value {
        json!({
            "id": self.id, "name": self.prompt.chars().take(48).collect::<String>(),
            "enabled": self.enabled, "schedule": {"kind":"Folder","path":self.folder},
            "message": self.prompt.chars().take(100).collect::<String>(),
            "origin": {"session_id": self.session}, "last_run": self.last_run,
            "last_status": self.last_status, "last_error": self.last_error,
            "next_run": null, "next_in": null
        })
    }

    fn scan(&self, data: &Path, root: &Path) -> Result<BTreeSet<String>, Error> {
        let unavailable = |_| Error::FolderUnavailable;
        if root.canonicalize().map_err(unavailable)? != self.root {
            return Err(Error::FolderUnavailable);
        }
        let hidden = crate::runtime::chat_workspace::hidden_from(data, &self.session);
        let path = self.root.join(&self.folder);
        if hidden.iter().any(|h| path.starts_with(h)) {
            return Err(Error::FolderUnavailable);
        }
        let mut dir = open_ambient_dir(&self.root, cap_primitives::ambient_authority())
            .map_err(unavailable)?;
        for part in Path::new(&self.folder).components() {
            let Component::Normal(part) = part else {
                return Err(Error::InvalidFolder);
            };
            dir = open_dir_nofollow(&dir, Path::new(part)).map_err(unavailable)?;
        }
        let mut names = BTreeSet::new();
        for (index, entry) in read_dir(&dir, Path::new("."))
            .map_err(unavailable)?
            .enumerate()
        {
            if index >= MAX_ENTRIES {
                return Err(Error::FolderTooLarge);
            }
            let entry = entry.map_err(unavailable)?;
            if let Ok(name) = entry.file_name().into_string()
                && !name.starts_with('.')
                && !hidden.iter().any(|h| path.join(&name).starts_with(h))
                && entry.file_type().map_err(unavailable)?.is_file()
            {
                names.insert(name);
            }
        }
        Ok(names)
    }

    fn deliver(
        &mut self,
        queue: &InProcessAgentOrchestrator,
        profile: &str,
        at: i64,
        message: &str,
    ) {
        match queue.enqueue_cron_fire_continuation(
            &self.session,
            profile,
            &self.id,
            at,
            message,
            false,
        ) {
            Ok(()) => {
                self.last_status = Some("ok".into());
                self.last_error = None;
            }
            Err(error) => {
                tracing::warn!(%error, job_id = %self.id, "folder batch handoff failed");
                self.last_status = Some("error".into());
                self.last_error = Some("cron_queue_store_io".into());
            }
        }
    }

    fn observe(&mut self, names: &BTreeSet<String>) -> Vec<String> {
        self.seen.retain(|name| names.contains(name));
        let mut new: BTreeSet<_> = names.difference(&self.seen).cloned().collect();
        let ready: Vec<_> = new
            .intersection(&self.pending)
            .take(BATCH)
            .cloned()
            .collect();
        for name in &ready {
            new.remove(name);
            self.seen.insert(name.clone());
        }
        self.pending = new;
        ready
    }
}

pub(super) struct Store {
    data: PathBuf,
    jobs: Vec<FolderJob>,
}

impl Store {
    fn save(&self) -> Result<(), Error> {
        let json = serde_json::to_string(&self.jobs).map_err(|_| Error::CronStoreIo)?;
        octos_bus::write_cron_json_atomic(&self.data.join(STORE), &json)
            .map_err(|_| Error::CronStoreIo)
    }

    pub(super) fn list(&self, session: &SessionKey) -> Vec<Value> {
        self.jobs
            .iter()
            .filter(|j| &j.session == session)
            .map(FolderJob::row)
            .collect()
    }

    pub(super) fn add(
        &mut self,
        session: SessionKey,
        workspace: PathBuf,
        folder: String,
        prompt: String,
    ) -> Result<Value, Error> {
        if folder.len() > 240
            || folder.split('/').any(|p| {
                p.is_empty()
                    || p.starts_with('.')
                    || p.contains(['\\', ':'])
                    || p.chars().any(char::is_control)
            })
        {
            return Err(Error::InvalidFolder);
        }
        if self.jobs.len() >= 16 {
            return Err(Error::FolderJobLimit);
        }
        let mut job = FolderJob {
            id: format!("folder-{}", uuid::Uuid::new_v4()),
            session,
            root: workspace
                .canonicalize()
                .map_err(|_| Error::FolderUnavailable)?,
            folder,
            prompt,
            enabled: true,
            seen: Default::default(),
            pending: Default::default(),
            last_run: None,
            last_status: None,
            last_error: None,
        };
        job.seen = job.scan(&self.data, &workspace)?;
        let row = job.row();
        self.jobs.push(job);
        self.save()?;
        Ok(row)
    }

    pub(super) fn toggle(
        &mut self,
        session: &SessionKey,
        profile: &str,
        id: &str,
        enabled: bool,
    ) -> Result<Value, Error> {
        let job = self
            .jobs
            .iter_mut()
            .find(|j| j.id == id && &j.session == session)
            .ok_or(Error::JobNotFound)?;
        if enabled && !job.enabled {
            let root = session_workspace_root_for_profile(Some(profile), session)
                .ok_or(Error::FolderUnavailable)?;
            job.seen = job.scan(&self.data, &root)?;
            job.pending.clear();
            job.last_error = None;
            job.last_status = None;
        }
        job.enabled = enabled;
        let row = job.row();
        self.save()?;
        Ok(row)
    }

    pub(super) fn delete(&mut self, session: &SessionKey, id: &str) -> Result<(), Error> {
        self.jobs.retain(|j| j.id != id || &j.session != session);
        self.save()
    }

    fn poll(&mut self, profile: &str, service: &octos_bus::CronService) -> Result<(), Error> {
        if !service.is_running() {
            return Ok(());
        }
        let mut changed = false;
        let mut batches = Vec::new();
        for (i, job) in self.jobs.iter_mut().enumerate().filter(|(_, j)| j.enabled) {
            let Some(root) = session_workspace_root_for_profile(Some(profile), &job.session) else {
                continue;
            };
            let names = match job.scan(&self.data, &root) {
                Ok(names) => names,
                Err(error) => {
                    job.enabled = false;
                    job.last_status = Some("disabled".into());
                    job.last_error = Some(error.reason().into());
                    changed = true;
                    continue;
                }
            };
            if job.pending.is_empty() && job.seen == names {
                continue;
            }
            changed = true;
            let batch = job.observe(&names);
            if !batch.is_empty() {
                let paths: Vec<_> = batch
                    .iter()
                    .map(|n| format!("{}/{n}", job.folder))
                    .collect();
                let message = format!(
                    "{}\n\nNew workspace files (JSON paths): {}",
                    job.prompt,
                    json!(paths)
                );
                let now = Utc::now()
                    .timestamp_millis()
                    .max(job.last_run.map_or(0, |t| t.timestamp_millis() + 1));
                job.last_run = DateTime::from_timestamp_millis(now);
                job.last_status = Some("reserved".into());
                batches.push((i, now, message));
            }
        }
        if !service.is_running() {
            return Ok(());
        }
        if changed {
            self.save()?;
        }
        if !batches.is_empty() {
            for (i, now, message) in batches {
                if !service.is_running() {
                    break;
                }
                self.jobs[i].deliver(default_agent_orchestrator(), profile, now, &message);
            }
            self.save()?;
        }
        Ok(())
    }
}

/// The file lock serializes scan/reservation with toggles and creation across serve processes.
pub(super) async fn access<T: Send + 'static>(
    data: PathBuf,
    f: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(move || {
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(data.join("folder-jobs.lock"))
            .map_err(|_| Error::CronStoreIo)?;
        fs2::FileExt::lock_exclusive(&lock).map_err(|_| Error::CronStoreIo)?;
        let jobs = match fs::read(data.join(STORE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::CronStoreIo)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return Err(Error::CronStoreIo),
        };
        f(&mut Store { data, jobs })
    })
    .await
    .map_err(|_| Error::CronStoreIo)?
}

pub(super) async fn exists(data: &Path) -> Result<bool, Error> {
    tokio::fs::try_exists(data.join(STORE))
        .await
        .map_err(|_| Error::CronStoreIo)
}

pub(crate) fn start(
    data: PathBuf,
    profile: String,
    service: std::sync::Arc<octos_bus::CronService>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let result = match exists(&data).await {
                Ok(false) => continue,
                Ok(true) => {
                    let profile = profile.clone();
                    let service = service.clone();
                    access(data.clone(), move |s| s.poll(&profile, &service)).await
                }
                Err(e) => Err(e),
            };
            if let Err(error) = result {
                tracing::warn!(%profile, reason = error.reason(), "folder trigger scan failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn arrivals_survive_reload_and_are_reserved_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_owned();
        let inbox = data.join("inbox");
        fs::create_dir(&inbox).unwrap();
        fs::write(inbox.join("existing"), "").unwrap();
        let root = data.clone();
        access(data.clone(), move |store| {
            store.add(
                SessionKey("web:files".into()),
                root,
                "inbox".into(),
                "Sort".into(),
            )
        })
        .await
        .unwrap();
        for i in 0..12 {
            fs::write(inbox.join(format!("{i:02}")), "").unwrap();
        }
        let mut queue = InProcessAgentOrchestrator::default();
        let supervisor = data.join("supervisor");
        queue.configure_supervisor_store(&supervisor).unwrap();
        fs::create_dir_all(supervisor.join("supervisor-events.jsonl")).unwrap();
        for expected in [0, 10, 2, 0] {
            let current = queue.clone();
            let root = data.clone();
            access(data.clone(), move |store| {
                let job = &mut store.jobs[0];
                let names = job.scan(&store.data, &root)?;
                let batch = job.observe(&names);
                assert_eq!(batch.len(), expected);
                if expected == 10 {
                    job.deliver(&current, "default", 1, "Sort new files");
                    assert_eq!(
                        current.pending_continuation_count_for_session_for_test(
                            &job.session,
                            "default"
                        ),
                        0
                    );
                } else if expected == 2 {
                    assert_eq!(job.row()["last_status"], "error");
                    assert_eq!(job.row()["last_error"], "cron_queue_store_io");
                }
                assert!(!batch.iter().any(|n| n == "existing"));
                store.save()
            })
            .await
            .unwrap();
            if expected == 10 {
                fs::remove_dir(supervisor.join("supervisor-events.jsonl")).unwrap();
                queue = InProcessAgentOrchestrator::default();
                queue.configure_supervisor_store(&supervisor).unwrap();
            }
        }
    }
}

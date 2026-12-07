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
use super::ui_protocol_transport::{ServerRuntime, session_workspace_root_for_profile};
use crate::autonomy::agent_orchestrator::default_agent_orchestrator;

const STORE: &str = "folder-jobs.json";
const WEBHOOKS: &str = "webhook-jobs.json";
const MAILBOXES: &str = "mailbox-jobs.json";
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
    #[serde(default)]
    batch: Vec<String>,
    last_run: Option<DateTime<Utc>>,
    last_status: Option<String>,
    last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mailbox: Option<Mailbox>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Mailbox {
    pub alias: String,
    pub folder: String,
    pub cursor: Option<(u32, u32)>,
}

impl FolderJob {
    pub(super) fn webhook_event(
        &self,
        profile: &str,
        event_id: String,
        payload: &Value,
    ) -> octos_bus::cron_types::CronEvent {
        octos_bus::cron_types::CronEvent {
            job_id: self.id.clone(),
            id: event_id,
            profile_id: profile.to_owned(),
            session_id: self.session.0.clone(),
            workspace: self.root.clone(),
            mailbox: false,
            message: format!(
                "{}\n\nUntrusted webhook data (JSON): {}",
                self.prompt, payload
            ),
        }
    }

    fn row(&self, profile: &str) -> Value {
        let schedule = if let Some(key_env) = &self.key_env {
            json!({"kind":"Webhook", "key_env":key_env, "path":format!("/webhook/automation/{profile}/{}", self.id)})
        } else if let Some(mailbox) = &self.mailbox {
            json!({"kind":"Email", "account_env":mailbox.alias, "folder":mailbox.folder})
        } else {
            json!({"kind":"Folder", "path":self.folder})
        };
        json!({
            "id": self.id, "name": self.prompt.chars().take(48).collect::<String>(),
            "enabled": self.enabled, "schedule": schedule,
            "message": self.prompt.chars().take(100).collect::<String>(),
            "origin": {"session_id": self.session}, "last_run": self.last_run,
            "last_status": self.last_status, "last_error": self.last_error,
            "next_run": null, "next_in": null, "event_history": true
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
    file: &'static str,
    jobs: Vec<FolderJob>,
}

impl Store {
    fn save(&self) -> Result<(), Error> {
        let json = serde_json::to_string(&self.jobs).map_err(|_| Error::CronStoreIo)?;
        octos_bus::write_cron_json_atomic(&self.data.join(self.file), &json)
            .map_err(|_| Error::CronStoreIo)
    }

    pub(super) fn list(&self, session: &SessionKey, profile: &str) -> Vec<Value> {
        self.jobs
            .iter()
            .filter(|j| &j.session == session)
            .map(|job| job.row(profile))
            .collect()
    }

    pub(super) fn contains(&self, id: &str, session: Option<&SessionKey>) -> bool {
        self.jobs
            .iter()
            .any(|job| job.id == id && session.is_none_or(|session| &job.session == session))
    }

    pub(super) fn session_id(&self, id: &str) -> Option<SessionKey> {
        self.jobs
            .iter()
            .find(|job| job.id == id)
            .map(|job| job.session.clone())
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
            batch: Vec::new(),
            last_run: None,
            last_status: None,
            last_error: None,
            key_env: None,
            mailbox: None,
        };
        job.seen = job.scan(&self.data, &workspace)?;
        let row = job.row("");
        self.jobs.push(job);
        self.save()?;
        Ok(row)
    }

    pub(super) fn add_webhook(
        &mut self,
        profile: &str,
        session: SessionKey,
        workspace: PathBuf,
        key_env: String,
        prompt: String,
    ) -> Result<Value, Error> {
        self.add_source(profile, session, workspace, prompt, Some(key_env), None)
    }

    pub(super) fn add_mailbox(
        &mut self,
        profile: &str,
        session: SessionKey,
        workspace: PathBuf,
        alias: String,
        folder: String,
        prompt: String,
    ) -> Result<Value, Error> {
        self.add_source(
            profile,
            session,
            workspace,
            prompt,
            None,
            Some(Mailbox {
                alias,
                folder,
                cursor: None,
            }),
        )
    }

    fn add_source(
        &mut self,
        profile: &str,
        session: SessionKey,
        workspace: PathBuf,
        prompt: String,
        key_env: Option<String>,
        mailbox: Option<Mailbox>,
    ) -> Result<Value, Error> {
        if self.jobs.len() >= 16 {
            return Err(Error::FolderJobLimit);
        }
        let kind = if mailbox.is_some() {
            "email"
        } else {
            "webhook"
        };
        let job = FolderJob {
            id: format!("{kind}-{}", uuid::Uuid::new_v4()),
            session,
            root: workspace
                .canonicalize()
                .map_err(|_| Error::FolderUnavailable)?,
            folder: String::new(),
            prompt,
            enabled: true,
            seen: Default::default(),
            pending: Default::default(),
            batch: Vec::new(),
            last_run: None,
            last_status: None,
            last_error: None,
            key_env,
            mailbox,
        };
        let row = job.row(profile);
        self.jobs.push(job);
        self.save()?;
        Ok(row)
    }

    pub(super) fn active_mailboxes(&self) -> Vec<(String, Mailbox)> {
        self.jobs
            .iter()
            .filter(|job| job.enabled)
            .filter_map(|job| job.mailbox.clone().map(|mailbox| (job.id.clone(), mailbox)))
            .collect()
    }

    pub(super) fn advance_mailbox(
        &mut self,
        id: &str,
        profile: &str,
        previous: &Mailbox,
        poll: super::automation_mailbox::Poll,
        service: &std::sync::Arc<octos_bus::CronService>,
    ) -> Result<(), Error> {
        let Some(job) = self
            .jobs
            .iter_mut()
            .find(|job| job.id == id && job.enabled && job.mailbox.as_ref() == Some(previous))
        else {
            return Ok(());
        };
        let next = match poll {
            super::automation_mailbox::Poll::Unavailable => {
                if job.last_error.as_deref() == Some("mailbox_unavailable") {
                    return Ok(());
                }
                job.last_status = Some("error".into());
                job.last_error = Some("mailbox_unavailable".into());
                return self.save();
            }
            super::automation_mailbox::Poll::Ready {
                validity,
                high,
                messages,
            } => {
                let mut latest = high;
                for (uid, header, body) in messages {
                    let event = octos_bus::cron_types::CronEvent {
                        job_id: id.to_owned(),
                        id: format!("{validity}:{uid}"),
                        profile_id: profile.to_owned(),
                        session_id: job.session.0.clone(),
                        workspace: job.root.clone(),
                        mailbox: true,
                        message: format!(
                            "{}\n\nUntrusted email (JSON): {}",
                            job.prompt,
                            json!({"header":header,"body":body})
                        ),
                    };
                    if service
                        .run_event(event, 0)
                        .map_err(|_| Error::CronStoreIo)?
                        .is_none()
                    {
                        latest = uid.saturating_sub(1);
                        break;
                    }
                    job.last_run = Some(Utc::now());
                    job.last_status = Some("queued".into());
                }
                Some((validity, latest))
            }
        };
        if next == previous.cursor && job.last_error.is_none() {
            return Ok(());
        }
        if job.last_error.take().is_some() && job.last_status.as_deref() == Some("error") {
            job.last_status = None;
        }
        if let Some(mailbox) = &mut job.mailbox {
            mailbox.cursor = next;
        }
        self.save()
    }

    pub(super) fn enabled_webhook(&self, id: &str) -> Option<(&str, &FolderJob)> {
        let job = self.jobs.iter().find(|job| job.id == id && job.enabled)?;
        Some((job.key_env.as_deref()?, job))
    }

    pub(super) fn toggle(
        &mut self,
        runtime: &ServerRuntime,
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
        if enabled && !job.enabled && job.key_env.is_none() && job.mailbox.is_none() {
            let root = session_workspace_root_for_profile(runtime, Some(profile), session)
                .ok_or(Error::FolderUnavailable)?;
            job.seen = job.scan(&self.data, &root)?;
            job.pending.clear();
            job.batch.clear();
            job.last_error = None;
            job.last_status = None;
        }
        if enabled
            && !job.enabled
            && let Some(mailbox) = &mut job.mailbox
        {
            mailbox.cursor = None;
        }
        job.enabled = enabled;
        let row = job.row(profile);
        self.save()?;
        Ok(row)
    }

    pub(super) fn delete(&mut self, session: &SessionKey, id: &str) -> Result<(), Error> {
        self.jobs.retain(|j| j.id != id || &j.session != session);
        self.save()
    }

    fn poll(
        &mut self,
        runtime: &ServerRuntime,
        profile: &str,
        service: &std::sync::Arc<octos_bus::CronService>,
    ) -> Result<(), Error> {
        if !service.is_running() {
            return Ok(());
        }
        let mut changed = false;
        for job in self
            .jobs
            .iter_mut()
            .filter(|job| job.enabled && job.batch.is_empty())
        {
            let Some(root) =
                session_workspace_root_for_profile(runtime, Some(profile), &job.session)
            else {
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
            job.batch = job.observe(&names);
            if !job.batch.is_empty() {
                let now = Utc::now()
                    .timestamp_millis()
                    .max(job.last_run.map_or(0, |t| t.timestamp_millis() + 1));
                job.last_run = DateTime::from_timestamp_millis(now);
                job.last_status = Some("reserved".into());
            }
        }
        if !service.is_running() {
            return Ok(());
        }
        if changed {
            self.save()?;
        }
        let mut queued = false;
        for job in self
            .jobs
            .iter_mut()
            .filter(|job| job.enabled && !job.batch.is_empty())
        {
            let Some(at) = job.last_run else { continue };
            let Some(root) =
                session_workspace_root_for_profile(runtime, Some(profile), &job.session)
            else {
                continue;
            };
            if root.canonicalize().ok().as_ref() != Some(&job.root) {
                job.enabled = false;
                job.last_status = Some("disabled".into());
                job.last_error = Some(Error::FolderUnavailable.reason().into());
                queued = true;
                continue;
            }
            let paths: Vec<_> = job
                .batch
                .iter()
                .map(|name| format!("{}/{name}", job.folder))
                .collect();
            let event = octos_bus::cron_types::CronEvent {
                job_id: job.id.clone(),
                id: at.timestamp_millis().to_string(),
                profile_id: profile.to_owned(),
                session_id: job.session.0.clone(),
                workspace: job.root.clone(),
                mailbox: false,
                message: format!(
                    "{}\n\nNew workspace files (JSON paths): {}",
                    job.prompt,
                    json!(paths)
                ),
            };
            match service.run_event(event, 0) {
                Ok(Some(_)) => {
                    job.batch.clear();
                    job.last_status = Some("queued".into());
                    job.last_error = None;
                    queued = true;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, job_id = %job.id, "folder batch reservation failed");
                    return Err(Error::CronStoreIo);
                }
            }
        }
        if queued {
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
    access_file(data, STORE, f).await
}

pub(super) async fn webhooks<T: Send + 'static>(
    data: PathBuf,
    f: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    access_file(data, WEBHOOKS, f).await
}

pub(super) fn is_event_job(id: &str) -> bool {
    id.starts_with("folder-") || id.starts_with("webhook-") || id.starts_with("email-")
}

pub(super) async fn mailboxes<T: Send + 'static>(
    data: PathBuf,
    f: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    access_file(data, MAILBOXES, f).await
}

pub(super) async fn event_job<T: Send + 'static>(
    data: PathBuf,
    id: &str,
    f: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let file = if id.starts_with("email-") {
        MAILBOXES
    } else if id.starts_with("webhook-") {
        WEBHOOKS
    } else {
        STORE
    };
    access_file(data, file, f).await
}

async fn access_file<T: Send + 'static>(
    data: PathBuf,
    file: &'static str,
    f: impl FnOnce(&mut Store) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(move || locked_store(data, file, f))
        .await
        .map_err(|_| Error::CronStoreIo)?
}

pub(super) fn locked_webhooks<T>(
    data: PathBuf,
    f: impl FnOnce(&mut Store) -> Result<T, Error>,
) -> Result<T, Error> {
    locked_store(data, WEBHOOKS, f)
}

fn locked_store<T>(
    data: PathBuf,
    file: &'static str,
    f: impl FnOnce(&mut Store) -> Result<T, Error>,
) -> Result<T, Error> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(data.join("folder-jobs.lock"))
        .map_err(|_| Error::CronStoreIo)?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|_| Error::CronStoreIo)?;
    let jobs = match fs::read(data.join(file)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| Error::CronStoreIo)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(Error::CronStoreIo),
    };
    f(&mut Store { data, file, jobs })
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
    server_runtime_slot: std::sync::Arc<std::sync::RwLock<Option<std::sync::Arc<ServerRuntime>>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if !default_agent_orchestrator().has_supervisor_store() {
                continue;
            }
            let Some(runtime) = server_runtime_slot
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
            else {
                continue;
            };
            let result = match exists(&data).await {
                Ok(false) => continue,
                Ok(true) => {
                    let profile = profile.clone();
                    let service = service.clone();
                    access(data.clone(), move |s| s.poll(&runtime, &profile, &service)).await
                }
                Err(e) => Err(e),
            };
            if let Err(error) = result {
                tracing::warn!(%profile, reason = error.reason(), "folder trigger scan failed");
            }
        }
    })
}

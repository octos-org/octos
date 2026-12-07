//! Browsers owned by admitted session stores. Only a tool action may launch one.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::page::{
    EventFrameNavigated, EventNavigatedWithinDocument,
};
use eyre::{Result, bail};
use futures::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, watch};

use super::BrowserSession;
use super::view::{BrowserViewConfig, FrameViewport, capture, document};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BrowserBinding {
    pub profile: String,
    pub session: String,
    pub workspace: PathBuf,
    pub store: PathBuf,
}

pub struct SessionBrowsers {
    config: Arc<BrowserViewConfig>,
    processes: Arc<Semaphore>,
    bindings: StdMutex<HashMap<BrowserBinding, Weak<SessionBrowser>>>,
    generations: Arc<AtomicU64>,
    storage: Arc<StdMutex<HashMap<u64, u64>>>,
}

impl SessionBrowsers {
    pub fn new(config: BrowserViewConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            processes: Arc::new(Semaphore::new(config.limits.max_live_browsers)),
            config: Arc::new(config),
            bindings: StdMutex::new(HashMap::new()),
            generations: Arc::new(AtomicU64::new(1)),
            storage: Arc::new(StdMutex::new(HashMap::new())),
        })
    }

    pub fn bind_tool(
        &self,
        tools: &mut crate::tools::ToolRegistry,
        config: Arc<crate::tools::tool_config::ToolConfigStore>,
        binding: BrowserBinding,
    ) {
        if tools.get_tool("browser").is_some() {
            let tool = super::BrowserTool::new()
                .with_config(config)
                .with_session_browser(self.for_store(binding));
            tools.register(tool);
        }
    }

    /// Retire tool handles and watches for the transcript that was deleted.
    pub async fn session_deleted(&self, profile: &str, session: &str, store: &Path) {
        let mut retired = Vec::new();
        self.bindings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, weak| {
                if key.profile != profile || key.session != session || key.store != store {
                    return true;
                }
                if let Some(browser) = weak.upgrade() {
                    browser.deleted.store(true, Ordering::Release);
                    browser
                        .state
                        .send_replace(BrowserUpdate::idle(Some("session_deleted")));
                    retired.push(browser);
                }
                false
            });
        for browser in retired {
            browser.stop(None, Some("session_deleted")).await;
        }
    }

    pub fn config(&self) -> &BrowserViewConfig {
        &self.config
    }

    pub fn for_store(&self, binding: BrowserBinding) -> Arc<SessionBrowser> {
        let mut map = self.bindings.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(browser) = map.get(&binding).and_then(Weak::upgrade) {
            return browser;
        }
        map.retain(|_, browser| browser.strong_count() > 0);
        let browser = Arc::new(SessionBrowser {
            config: self.config.clone(),
            processes: self.processes.clone(),
            generations: self.generations.clone(),
            storage: self.storage.clone(),
            viewers: Arc::new(Semaphore::new(self.config.limits.max_viewers_per_session)),
            live: Mutex::new(None),
            deleted: AtomicBool::new(false),
            state: watch::Sender::new(BrowserUpdate::idle(None)),
            action: Mutex::new(()),
            rejected_navigation: AtomicU64::new(0),
        });
        map.insert(binding, Arc::downgrade(&browser));
        browser
    }
}

#[derive(Clone, Default)]
pub struct BrowserUpdate {
    pub reason: Option<&'static str>,
    pub browser_generation: Option<u64>,
    pub page_generation: Option<u64>,
    pub origin: Option<String>,
    pub viewport: Option<FrameViewport>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub frame: Option<Arc<BrowserFrame>>,
}

impl BrowserUpdate {
    fn idle(reason: Option<&'static str>) -> Self {
        Self {
            reason,
            updated_at: chrono::Utc::now(),
            ..Self::default()
        }
    }
}

pub struct BrowserFrame {
    pub sequence: u64,
    pub captured_at: chrono::DateTime<chrono::Utc>,
    pub viewport: FrameViewport,
    pub data: String,
}

struct Running {
    chrome: BrowserSession,
    _usage: StorageUsage,
    _permit: OwnedSemaphorePermit,
    last_action: Instant,
    generation: u64,
    pid: sysinfo::Pid,
    directory: PathBuf,
}

struct StorageUsage {
    sizes: Arc<StdMutex<HashMap<u64, u64>>>,
    generation: u64,
}

impl Drop for StorageUsage {
    fn drop(&mut self) {
        self.sizes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.generation);
    }
}

pub struct SessionBrowser {
    pub(super) config: Arc<BrowserViewConfig>,
    processes: Arc<Semaphore>,
    generations: Arc<AtomicU64>,
    storage: Arc<StdMutex<HashMap<u64, u64>>>,
    viewers: Arc<Semaphore>,
    live: Mutex<Option<Running>>,
    deleted: AtomicBool,
    state: watch::Sender<BrowserUpdate>,
    pub(super) action: Mutex<()>,
    pub(super) rejected_navigation: AtomicU64,
}

impl SessionBrowser {
    pub fn state(&self) -> BrowserUpdate {
        self.state.borrow().clone()
    }

    pub fn watch(&self) -> Option<(OwnedSemaphorePermit, watch::Receiver<BrowserUpdate>)> {
        if self.deleted.load(Ordering::Acquire) {
            return None;
        }
        let permit = self.viewers.clone().try_acquire_owned().ok()?;
        Some((permit, self.state.subscribe()))
    }

    pub fn executable_available() -> bool {
        chromiumoxide::detection::default_executable(Default::default())
            .is_ok_and(|path| path.is_file())
    }

    pub(super) async fn tool_page(self: &Arc<Self>) -> Result<Page> {
        let mut live = self.live.lock().await;
        if self.deleted.load(Ordering::Acquire) {
            bail!("Session was deleted");
        }
        if let Some(running) = live.as_mut() {
            running.last_action = Instant::now();
            return Ok(running.chrome.page.clone());
        }
        let permit = self.processes.clone().try_acquire_owned().map_err(|_| {
            self.state
                .send_replace(BrowserUpdate::idle(Some("at_capacity")));
            eyre::eyre!("Session browser limit reached")
        })?;
        let mut chrome = BrowserSession::launch(Some(&self.config.limits), None)
            .await
            .map_err(|_| {
                let reason = if Self::executable_available() {
                    "crashed"
                } else {
                    "executable_missing"
                };
                self.state.send_replace(BrowserUpdate::idle(Some(reason)));
                eyre::eyre!("Could not start the session browser ({reason})")
            })?;
        if self.deleted.load(Ordering::Acquire) {
            chrome.shutdown().await;
            bail!("Session was deleted");
        }
        let page = chrome.page.clone();
        let pid = chrome
            .browser
            .get_mut_child()
            .and_then(|child| child.inner.id())
            .ok_or_else(|| eyre::eyre!("Session browser exited during launch"))?;
        let dir = chrome.storage.path().to_owned();
        let navigations = page.event_listener::<EventFrameNavigated>().await?;
        let within = page
            .event_listener::<EventNavigatedWithinDocument>()
            .await?;
        let generation = self.generations.fetch_add(1, Ordering::Relaxed);
        *live = Some(Running {
            chrome,
            _usage: StorageUsage {
                sizes: self.storage.clone(),
                generation,
            },
            _permit: permit,
            last_action: Instant::now(),
            generation,
            pid: sysinfo::Pid::from_u32(pid),
            directory: dir,
        });
        self.state.send_replace(BrowserUpdate {
            browser_generation: Some(generation),
            page_generation: Some(self.generations.fetch_add(1, Ordering::Relaxed)),
            viewport: Some(self.viewport()),
            ..BrowserUpdate::idle(None)
        });
        tokio::spawn(observe_page(
            Arc::downgrade(self),
            generation,
            page.clone(),
            navigations,
            within,
        ));
        tokio::spawn(monitor_process(Arc::downgrade(self), generation));
        Ok(page)
    }

    fn viewport(&self) -> FrameViewport {
        FrameViewport {
            width: self.config.limits.max_frame_width,
            height: self.config.limits.max_frame_height,
        }
    }

    pub async fn stop(&self, generation: Option<u64>, reason: Option<&'static str>) {
        let mut live = self.live.lock().await;
        if generation.is_some() && live.as_ref().map(|r| r.generation) != generation {
            return;
        }
        if let Some(running) = live.take() {
            let reason = if self.deleted.load(Ordering::Acquire) {
                Some("session_deleted")
            } else {
                reason
            };
            self.state.send_replace(BrowserUpdate::idle(reason));
            running.chrome.shutdown().await;
        }
    }
}

async fn observe_page(
    browser: Weak<SessionBrowser>,
    generation: u64,
    page: Page,
    mut navigations: chromiumoxide::listeners::EventStream<EventFrameNavigated>,
    mut within: chromiumoxide::listeners::EventStream<EventNavigatedWithinDocument>,
) {
    let Some(owner) = browser.upgrade() else {
        return;
    };
    let mut clock =
        tokio::time::interval(Duration::from_secs(1) / owner.config.limits.max_frames_per_second);
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    drop(owner);
    let mut sequence = 0;
    let mut next_capture = Instant::now();
    loop {
        let changed = tokio::select! {
            event = navigations.next() => match event {
                Some(event) if event.frame.parent_id.is_none() => true,
                Some(_) => continue,
                None => break,
            },
            event = within.next() => match event {
                Some(event) if page.mainframe().await.ok().flatten().as_ref() == Some(&event.frame_id) => true,
                Some(_) => continue,
                None => break,
            },
            _ = clock.tick() => false,
        };
        let Some(owner) = browser.upgrade() else {
            break;
        };
        if owner.state.borrow().browser_generation != Some(generation) {
            break;
        }
        if !changed && owner.state.receiver_count() == 0 {
            owner
                .state
                .send_if_modified(|state| state.frame.take().is_some());
            continue;
        }
        let Ok(doc) = document(&page).await else {
            break;
        };
        if doc.address != "about:blank" && !owner.config.allows(&doc.address) {
            owner.rejected_navigation.fetch_add(1, Ordering::Release);
            owner.state.send_modify(|state| {
                state.frame = None;
                state.origin = None;
            });
            if page.goto("about:blank").await.is_err() {
                break;
            }
            continue;
        }
        let origin = doc.origin();
        if changed || owner.state.borrow().origin != origin {
            owner.state.send_if_modified(|state| {
                if state.browser_generation != Some(generation) {
                    return false;
                }
                state.page_generation = Some(owner.generations.fetch_add(1, Ordering::Relaxed));
                state.origin = origin;
                state.updated_at = chrono::Utc::now();
                state.frame = None;
                true
            });
            continue;
        }
        if owner.state.receiver_count() > 0 && Instant::now() >= next_capture {
            match capture(&page, &owner.config, &doc).await {
                Ok(Some((viewport, data))) => {
                    next_capture = Instant::now()
                        + Duration::from_secs(1) / owner.config.limits.max_frames_per_second;
                    sequence += 1;
                    owner.state.send_if_modified(|state| {
                        if state.browser_generation != Some(generation) {
                            return false;
                        }
                        state.frame = Some(Arc::new(BrowserFrame {
                            sequence,
                            captured_at: chrono::Utc::now(),
                            viewport,
                            data,
                        }));
                        true
                    });
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
    }
    if let Some(owner) = browser.upgrade() {
        owner.stop(Some(generation), Some("crashed")).await;
    }
}

async fn monitor_process(browser: Weak<SessionBrowser>, generation: u64) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let Some(owner) = browser.upgrade() else {
            break;
        };
        let (pid, dir, idle) = {
            let guard = owner.live.lock().await;
            let Some(running) = guard.as_ref().filter(|r| r.generation == generation) else {
                break;
            };
            (
                running.pid,
                running.directory.clone(),
                running.last_action.elapsed(),
            )
        };
        let limits = &owner.config.limits;
        let usage = if idle < Duration::from_secs(limits.idle_stop_seconds) {
            Some(tokio::task::spawn_blocking(move || usage(pid, &dir)).await)
        } else {
            None
        };
        let mut guard = owner.live.lock().await;
        let Some(running) = guard.as_ref().filter(|r| r.generation == generation) else {
            break;
        };
        let reason = match usage {
            None if running.last_action.elapsed()
                < Duration::from_secs(limits.idle_stop_seconds) =>
            {
                continue;
            }
            None => None,
            Some(Ok(Ok((memory, bytes)))) => {
                let mut sizes = owner.storage.lock().unwrap_or_else(|err| err.into_inner());
                sizes.insert(generation, bytes);
                if memory > limits.max_memory_bytes {
                    Some("memory_limit")
                } else if bytes > limits.max_profile_bytes
                    || sizes.values().copied().sum::<u64>() > limits.max_total_profile_bytes
                {
                    Some("storage_limit")
                } else {
                    continue;
                }
            }
            _ => Some("crashed"),
        };
        if let Some(running) = guard.take() {
            owner.state.send_replace(BrowserUpdate::idle(reason));
            running.chrome.shutdown().await;
        }
        break;
    }
}

fn process_memory(process: &sysinfo::Process) -> u64 {
    // Chrome maps many of the same pages into its renderer and helper processes.
    // Sum proportional resident memory when the kernel exposes it.
    #[cfg(target_os = "linux")]
    if let Ok(rollup) = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", process.pid()))
        && let Some(kib) = rollup.lines().find_map(|line| {
            line.strip_prefix("Pss:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    {
        return kib.saturating_mul(1024);
    }
    process.memory()
}

fn usage(pid: sysinfo::Pid, directory: &Path) -> Result<(u64, u64)> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};
    let system = System::new_with_specifics(
        RefreshKind::nothing()
            .with_processes(ProcessRefreshKind::nothing().without_tasks().with_memory()),
    );
    if system.process(pid).is_none() {
        bail!("Browser process exited");
    }
    let mut children = HashMap::<_, Vec<_>>::new();
    for proc in system.processes().values() {
        if let Some(parent) = proc.parent() {
            children.entry(parent).or_default().push(proc.pid());
        }
    }
    let mut memory = 0;
    let mut pending = vec![pid];
    while let Some(process) = pending.pop() {
        memory += system.process(process).map_or(0, process_memory);
        pending.extend(children.remove(&process).unwrap_or_default());
    }
    let mut bytes = 0;
    for entry in walkdir::WalkDir::new(directory).follow_links(false) {
        let entry = match entry {
            Err(e)
                if e.io_error()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            entry => entry?,
        };
        if entry.file_type().is_file() {
            match entry.metadata() {
                Ok(metadata) => bytes += metadata.len(),
                Err(e)
                    if e.io_error()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok((memory, bytes))
}

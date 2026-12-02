//! Browsers owned by admitted session stores. Only a tool action may launch one.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::page::{
    EventFrameNavigated, EventNavigatedWithinDocument,
};
use eyre::{Result, bail};
use futures::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use super::BrowserSession;
use super::view::BrowserViewConfig;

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
            live: Mutex::new(None),
            action: Mutex::new(()),
            rejected_navigation: AtomicU64::new(0),
        });
        map.insert(binding, Arc::downgrade(&browser));
        browser
    }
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
    live: Mutex<Option<Running>>,
    pub(super) action: Mutex<()>,
    pub(super) rejected_navigation: AtomicU64,
}

impl SessionBrowser {
    pub(super) async fn tool_page(self: &Arc<Self>) -> Result<Page> {
        let mut live = self.live.lock().await;
        if let Some(running) = live.as_mut() {
            running.last_action = Instant::now();
            return Ok(running.chrome.page.clone());
        }
        let permit = self
            .processes
            .clone()
            .try_acquire_owned()
            .map_err(|_| eyre::eyre!("Session browser limit reached"))?;
        let mut chrome = BrowserSession::launch(Some(&self.config.limits)).await?;
        let page = chrome.page.clone();
        let pid = chrome
            .browser
            .get_mut_child()
            .and_then(|child| child.inner.id())
            .ok_or_else(|| eyre::eyre!("Session browser exited during launch"))?;
        let dir = chrome._temp_dir.path().to_owned();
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

    pub(super) async fn stop(&self, generation: Option<u64>) {
        let mut live = self.live.lock().await;
        if generation.is_some() && live.as_ref().map(|r| r.generation) != generation {
            return;
        }
        if let Some(running) = live.take() {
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
    loop {
        tokio::select! {
            event = navigations.next() => match event {
                Some(event) if event.frame.parent_id.is_none() => {},
                Some(_) => continue,
                None => break,
            },
            event = within.next() => match event {
                Some(event) if page.mainframe().await.ok().flatten().as_ref() == Some(&event.frame_id) => {},
                Some(_) => continue,
                None => break,
            },
        }
        let Some(owner) = browser.upgrade() else {
            break;
        };
        let Ok(address) = document_url(&page).await else {
            break;
        };
        if address != "about:blank" && !owner.config.allows(&address) {
            owner.rejected_navigation.fetch_add(1, Ordering::Release);
            if page.goto("about:blank").await.is_err() {
                break;
            }
        }
    }
    if let Some(owner) = browser.upgrade() {
        owner.stop(Some(generation)).await;
    }
}

pub(super) async fn document_url(page: &Page) -> Result<String> {
    use chromiumoxide::cdp::browser_protocol::page::GetFrameTreeParams;
    Ok(page
        .execute(GetFrameTreeParams::default())
        .await?
        .result
        .frame_tree
        .frame
        .url)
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
        match usage {
            None if running.last_action.elapsed()
                < Duration::from_secs(limits.idle_stop_seconds) =>
            {
                continue;
            }
            Some(Ok(Ok((memory, bytes)))) => {
                let mut sizes = owner.storage.lock().unwrap_or_else(|err| err.into_inner());
                sizes.insert(generation, bytes);
                if memory <= limits.max_memory_bytes
                    && bytes <= limits.max_profile_bytes
                    && sizes.values().copied().sum::<u64>() <= limits.max_total_profile_bytes
                {
                    continue;
                }
            }
            _ => {}
        }
        if let Some(running) = guard.take() {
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

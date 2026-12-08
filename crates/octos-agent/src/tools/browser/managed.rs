//! Browsers owned by admitted session stores. Only a tool action may launch one.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::browser::{
    EventDownloadProgress, EventDownloadWillBegin,
};
use chromiumoxide::cdp::browser_protocol::page::{
    EventFrameNavigated, EventNavigatedWithinDocument,
};
use chromiumoxide::listeners::EventStream;
use eyre::{Result, bail};
use futures::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, watch};

use super::BrowserSession;
use super::downloads::{
    cancel_cdp_download, set_download_behavior_allow, set_download_behavior_deny,
};
use super::effects::{BrowserEffectOutcome, BrowserEffectSnapshot};
use super::handoff::{
    BrowserInputEvent, ControlMode, ControlSnapshot, HandoffError, dispatch_cdp_input,
    origins_match,
};
use super::nav_filter::ManagedFilterContext;
use super::observe::{AgentActionSnapshot, ObservedSnapshot};
use super::profiles::{
    PersistentProfilePaths, PersistentProfileStore, checkpoint_cookies, restore_cookies,
};
use super::view::{BrowserViewConfig, Document, FrameViewport, capture, document};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BrowserBinding {
    pub profile: String,
    pub session: String,
    pub workspace: PathBuf,
    pub store: PathBuf,
}

pub struct SessionBrowsers {
    config: Arc<BrowserViewConfig>,
    profiles: Option<Arc<PersistentProfileStore>>,
    processes: Arc<Semaphore>,
    bindings: StdMutex<HashMap<BrowserBinding, Weak<SessionBrowser>>>,
    generations: Arc<AtomicU64>,
    storage: Arc<StdMutex<HashMap<u64, u64>>>,
}

impl SessionBrowsers {
    pub fn new(config: BrowserViewConfig) -> Result<Self> {
        config.validate()?;
        let profiles = config
            .isolated_profile_root()
            .and_then(|root| PersistentProfileStore::open(root).ok())
            .map(Arc::new);
        Ok(Self {
            processes: Arc::new(Semaphore::new(config.limits.max_live_browsers)),
            config: Arc::new(config),
            profiles,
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
    ) -> Option<Arc<SessionBrowser>> {
        if tools.get_tool("browser").is_some() {
            let browser = self.for_store(binding);
            let tool = super::BrowserTool::new()
                .with_config(config)
                .with_session_browser(browser.clone());
            tools.register(tool);
            return Some(browser);
        }
        None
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
        if let Some(profiles) = &self.profiles {
            profiles.forget_session(profile, session, store);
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
        let initial = BrowserUpdate::idle(None);
        let browser = Arc::new(SessionBrowser {
            config: self.config.clone(),
            binding: binding.clone(),
            owner: StdMutex::new(None),
            profiles: self.profiles.clone(),
            processes: self.processes.clone(),
            generations: self.generations.clone(),
            storage: self.storage.clone(),
            viewers: Arc::new(Semaphore::new(self.config.limits.max_viewers_per_session)),
            live: Mutex::new(None),
            deleted: AtomicBool::new(false),
            pausing: AtomicBool::new(false),
            forgotten_epoch: AtomicU64::new(0),
            state: watch::Sender::new(initial),
            action: Mutex::new(()),
            rejected_navigation: Arc::new(AtomicU64::new(0)),
            dispatched_actions: StdMutex::new(HashSet::new()),
            download_active: AtomicBool::new(false),
            observed: StdMutex::new(None),
            step_tracker: StdMutex::new((String::new(), 0)),
            action_seq: AtomicU64::new(0),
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
    pub control: ControlSnapshot,
    pub effect: BrowserEffectSnapshot,
    pub agent_action: AgentActionSnapshot,
}

impl BrowserUpdate {
    fn idle(reason: Option<&'static str>) -> Self {
        Self {
            reason,
            updated_at: chrono::Utc::now(),
            ..Self::default()
        }
    }

    fn idle_preserving_remember(reason: Option<&'static str>, prev: &BrowserUpdate) -> Self {
        let mut next = Self::idle(reason);
        if !matches!(reason, Some("forgotten" | "session_deleted")) {
            next.control.remember_login = prev.control.remember_login;
            next.control.remember_login_expires_at = prev.control.remember_login_expires_at;
            if prev.effect.outcome == BrowserEffectOutcome::Unknown {
                next.effect.outcome = BrowserEffectOutcome::Unknown;
                next.effect.outcome_detail = prev.effect.outcome_detail.clone();
                next.effect.unknown_outcome_origin = prev.effect.unknown_outcome_origin.clone();
                next.effect.unknown_outcome_summary = prev.effect.unknown_outcome_summary.clone();
            }
        }
        next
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

struct ClearFlag<'a>(&'a AtomicBool);

impl Drop for ClearFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct SessionBrowser {
    pub(super) config: Arc<BrowserViewConfig>,
    binding: BrowserBinding,
    owner: StdMutex<Option<String>>,
    profiles: Option<Arc<PersistentProfileStore>>,
    processes: Arc<Semaphore>,
    generations: Arc<AtomicU64>,
    storage: Arc<StdMutex<HashMap<u64, u64>>>,
    viewers: Arc<Semaphore>,
    live: Mutex<Option<Running>>,
    deleted: AtomicBool,
    pausing: AtomicBool,
    forgotten_epoch: AtomicU64,
    state: watch::Sender<BrowserUpdate>,
    pub(super) action: Mutex<()>,
    pub(super) rejected_navigation: Arc<AtomicU64>,
    dispatched_actions: StdMutex<HashSet<String>>,
    pub download_active: AtomicBool,
    observed: StdMutex<Option<ObservedSnapshot>>,
    step_tracker: StdMutex<(String, u32)>,
    action_seq: AtomicU64,
}

impl SessionBrowser {
    pub fn state(&self) -> BrowserUpdate {
        self.state.borrow().clone()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<BrowserUpdate> {
        self.state.subscribe()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.binding.workspace
    }

    pub(super) fn sync_live_document(&self, doc: &Document) -> Result<(u64, u64)> {
        let origin = doc.origin();
        let mut out = None;
        self.state.send_modify(|s| {
            let Some(bgen) = s.browser_generation else {
                return;
            };
            if s.origin != origin || s.page_generation.is_none() {
                s.page_generation = Some(self.generations.fetch_add(1, Ordering::Relaxed));
                s.origin = origin.clone();
                s.frame = None;
                s.updated_at = chrono::Utc::now();
            }
            if let Some(pgen) = s.page_generation {
                out = Some((bgen, pgen));
            }
        });
        out.ok_or_else(|| eyre::eyre!("Session browser is not running"))
    }

    pub(super) fn set_observed(&self, snap: ObservedSnapshot) {
        *self.observed.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
    }

    pub fn observed_snapshot(&self) -> Option<ObservedSnapshot> {
        self.observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn agent_step_status(&self) -> (u32, u32) {
        let (_, used) = &*self.step_tracker.lock().unwrap_or_else(|e| e.into_inner());
        (*used, self.config.max_agent_actions_per_turn)
    }

    pub(super) fn reset_agent_steps(&self) {
        let mut guard = self.step_tracker.lock().unwrap_or_else(|e| e.into_inner());
        guard.1 = 0;
    }

    pub(super) fn consume_agent_step(
        &self,
        scope: &str,
    ) -> std::result::Result<(u32, u32), (u32, u32)> {
        let max = self.config.max_agent_actions_per_turn;
        let mut guard = self.step_tracker.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0 != scope {
            guard.0.clear();
            guard.0.push_str(scope);
            guard.1 = 0;
        }
        if guard.1 >= max {
            return Err((guard.1, max));
        }
        guard.1 += 1;
        Ok((guard.1, max))
    }

    pub(super) fn pause_for_step_limit(&self, kind: &str, used: u32, max: u32) {
        let seq = self.action_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = chrono::Utc::now();
        let detail = format!("Step limit reached ({used}/{max}); paused for owner review");
        self.state.send_modify(|s| {
            if s.control.mode == ControlMode::Agent {
                s.control.mode = ControlMode::Paused;
            }
            if !s.control.private {
                s.agent_action = AgentActionSnapshot {
                    sequence: seq,
                    kind: Some(kind.to_owned()),
                    x: None,
                    y: None,
                    label: None,
                    status: "paused".to_owned(),
                    detail: Some(detail.clone()),
                    at: Some(now),
                    steps_used: used,
                    max_steps: max,
                };
            }
            s.updated_at = now;
        });
    }

    pub(super) fn record_agent_action(
        &self,
        kind: &str,
        x: Option<f64>,
        y: Option<f64>,
        label: Option<String>,
        status: &str,
        detail: Option<String>,
    ) {
        let (steps_used, max_steps) = self.agent_step_status();
        let seq = self.action_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = chrono::Utc::now();
        self.state.send_modify(|s| {
            if s.control.private {
                return;
            }
            s.agent_action = AgentActionSnapshot {
                sequence: seq,
                kind: Some(kind.to_owned()),
                x,
                y,
                label: label.clone(),
                status: status.to_owned(),
                detail: detail.clone(),
                at: Some(now),
                steps_used,
                max_steps,
            };
            s.updated_at = now;
        });
    }

    pub fn update_effect(&self, f: impl FnOnce(&mut BrowserEffectSnapshot)) {
        self.state.send_modify(|s| {
            f(&mut s.effect);
            s.updated_at = chrono::Utc::now();
        });
    }

    pub fn try_mark_dispatched(&self, action_id: &str) -> bool {
        let mut set = self
            .dispatched_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() > 256 {
            set.clear();
        }
        set.insert(action_id.to_owned())
    }

    pub fn has_unknown_outcome(&self) -> bool {
        self.state.borrow().effect.outcome == BrowserEffectOutcome::Unknown
    }

    pub fn set_unknown_outcome(&self, origin: String, summary: String, detail: String) {
        self.update_effect(|e| {
            e.pending_action_id = None;
            e.pending_kind = None;
            e.downloading = false;
            e.outcome = BrowserEffectOutcome::Unknown;
            e.outcome_detail = Some(detail);
            e.unknown_outcome_origin = Some(origin);
            e.unknown_outcome_summary = Some(summary);
        });
    }

    pub async fn check_effect_state(&self) -> Result<(bool, BrowserUpdate), HandoffError> {
        if !self.config.effects_enabled {
            return Err(HandoffError::Disabled);
        }
        {
            let live = self.live.lock().await;
            if let Some(running) = live.as_ref() {
                let _ = self.live_verified_origin(running).await;
            }
        }
        let mut cleared = false;
        self.state.send_modify(|s| {
            if s.effect.outcome == BrowserEffectOutcome::Unknown {
                cleared = true;
                s.effect.outcome = BrowserEffectOutcome::Idle;
                s.effect.outcome_detail = Some("Page state checked by owner".to_owned());
                s.effect.unknown_outcome_origin = None;
                s.effect.unknown_outcome_summary = None;
                s.updated_at = chrono::Utc::now();
            }
        });
        Ok((cleared, self.state.borrow().clone()))
    }

    pub async fn begin_cdp_download(
        &self,
        staging_dir: &Path,
    ) -> Result<(
        EventStream<EventDownloadWillBegin>,
        EventStream<EventDownloadProgress>,
    )> {
        let live = self.live.lock().await;
        let running = live
            .as_ref()
            .ok_or_else(|| eyre::eyre!("Session browser is not running"))?;
        let will_begin = running
            .chrome
            .browser
            .event_listener::<EventDownloadWillBegin>()
            .await?;
        let progress = running
            .chrome
            .browser
            .event_listener::<EventDownloadProgress>()
            .await?;
        set_download_behavior_allow(&running.chrome.browser, staging_dir).await?;
        Ok((will_begin, progress))
    }

    pub async fn finish_cdp_download(&self, cancel_guid: Option<&str>) {
        let live = self.live.lock().await;
        if let Some(running) = live.as_ref() {
            if let Some(guid) = cancel_guid {
                cancel_cdp_download(&running.chrome.browser, guid).await;
            }
            let _ = set_download_behavior_deny(&running.chrome.browser).await;
        }
    }

    pub fn forgotten_epoch(&self) -> u64 {
        self.forgotten_epoch.load(Ordering::Acquire)
    }

    pub fn is_paused_for_human(&self) -> bool {
        self.pausing.load(Ordering::Acquire)
            || self.state.borrow().control.mode != ControlMode::Agent
    }

    pub fn bound_owner(&self) -> Option<String> {
        self.owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|s| !s.is_empty())
    }

    /// Bind the authenticated owner to this session browser. Once bound,
    /// a different owner cannot replace or reuse this browser handle.
    pub fn bind_owner(&self, owner_subject: &str) -> bool {
        if owner_subject.is_empty() {
            return false;
        }
        let mut slot = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_deref() {
            None => {
                *slot = Some(owner_subject.to_owned());
                drop(slot);
                self.sync_remember_status();
                true
            }
            Some(existing) if existing == owner_subject => {
                drop(slot);
                self.sync_remember_status();
                true
            }
            Some(_) => false,
        }
    }

    fn active_profile_for_bound_owner(&self) -> Option<(String, PersistentProfilePaths)> {
        let owner = self.bound_owner()?;
        let paths = self
            .profiles
            .as_ref()?
            .lookup_active(&self.binding, &owner)?;
        Some((owner, paths))
    }

    pub fn remember_login_available(&self) -> bool {
        self.config.handoff_enabled
            && self.bound_owner().is_some_and(|owner| {
                self.profiles
                    .as_ref()
                    .is_some_and(|p| p.can_use(&self.binding, &owner))
            })
    }

    pub fn sync_remember_status(&self) {
        let active = self.active_profile_for_bound_owner();
        let (rem, exp) = match active {
            Some((_, p)) => (true, Some(p.expires_at)),
            None => (false, None),
        };
        self.state.send_if_modified(|s| {
            if s.control.remember_login == rem && s.control.remember_login_expires_at == exp {
                return false;
            }
            s.control.remember_login = rem;
            s.control.remember_login_expires_at = exp;
            true
        });
    }

    async fn live_verified_origin(&self, running: &Running) -> Option<String> {
        let origin = document(&running.chrome.page).await.ok().and_then(|doc| {
            self.config
                .allows(&doc.address)
                .then(|| doc.origin())
                .flatten()
        });
        if self.state.borrow().origin != origin {
            let generation = running.generation;
            let next_origin = origin.clone();
            self.state.send_if_modified(|s| {
                if s.browser_generation != Some(generation) {
                    return false;
                }
                s.page_generation = Some(self.generations.fetch_add(1, Ordering::Relaxed));
                s.origin = next_origin;
                s.frame = None;
                s.updated_at = chrono::Utc::now();
                true
            });
        }
        origin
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
        let persisted = self.active_profile_for_bound_owner();
        let mut chrome = BrowserSession::launch(
            Some(&self.config.limits),
            persisted.as_ref().map(|(_, p)| p.chrome_dir.clone()),
            Some(ManagedFilterContext {
                config: self.config.clone(),
                rejected_navigation: self.rejected_navigation.clone(),
            }),
        )
        .await
        .map_err(|_| {
            let reason = if Self::executable_available() {
                "crashed"
            } else {
                "executable_missing"
            };
            let prev = self.state.borrow().clone();
            self.state
                .send_replace(BrowserUpdate::idle_preserving_remember(Some(reason), &prev));
            eyre::eyre!("Could not start the session browser ({reason})")
        })?;
        if self.deleted.load(Ordering::Acquire) {
            chrome.shutdown().await;
            bail!("Session was deleted");
        }
        let page = chrome.page.clone();
        if let Some((owner_subject, paths)) = &persisted {
            restore_cookies(&page, &paths.cookies_file).await;
            if let Some(store) = &self.profiles {
                store.touch(
                    &self.binding,
                    owner_subject,
                    self.config.remembered_login_ttl_days,
                );
            }
        }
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
        let prev_state = self.state.borrow().clone();
        let mut initial = BrowserUpdate::idle_preserving_remember(None, &prev_state);
        initial.browser_generation = Some(generation);
        initial.page_generation = Some(self.generations.fetch_add(1, Ordering::Relaxed));
        initial.viewport = Some(self.viewport());
        self.state.send_replace(initial);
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
            *self.observed.lock().unwrap_or_else(|e| e.into_inner()) = None;
            let reason = if self.deleted.load(Ordering::Acquire) {
                Some("session_deleted")
            } else {
                reason
            };
            if !matches!(reason, Some("forgotten" | "session_deleted"))
                && let Some((_, paths)) = self.active_profile_for_bound_owner()
            {
                checkpoint_cookies(&running.chrome.page, &paths.cookies_file).await;
            }
            let prev = self.state.borrow().clone();
            self.state
                .send_replace(BrowserUpdate::idle_preserving_remember(reason, &prev));
            running.chrome.shutdown().await;
        }
    }

    pub async fn take_control(
        &self,
        conn_id: u64,
        controller_id: String,
        private: bool,
        confirmed_origin: Option<&str>,
    ) -> Result<BrowserUpdate, HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        self.expire_lease_if_needed().await;
        {
            let cur = self.state.borrow().clone();
            if cur.browser_generation.is_none() {
                return Err(HandoffError::NotRunning);
            }
            if cur.control.lease_id.is_some() && cur.control.controller_conn != Some(conn_id) {
                return Err(HandoffError::ControlHeld);
            }
        }
        self.pausing.store(true, Ordering::Release);
        let _clear = ClearFlag(&self.pausing);
        let _settle = self.action.lock().await;
        let mut live = self.live.lock().await;
        let Some(running) = live.as_mut() else {
            return Err(HandoffError::NotRunning);
        };
        let cur = self.state.borrow().clone();
        if cur.control.lease_id.is_some() && cur.control.controller_conn != Some(conn_id) {
            return Err(HandoffError::ControlHeld);
        }
        if private {
            let live_origin = self.live_verified_origin(running).await;
            if !origins_match(live_origin.as_deref(), confirmed_origin) {
                return Err(HandoffError::OriginMismatch {
                    current_origin: live_origin,
                });
            }
        }
        let now = chrono::Utc::now();
        let expires_at = now + chrono::Duration::seconds(self.config.control_lease_seconds as i64);
        let lease_id = cur
            .control
            .lease_id
            .filter(|_| cur.control.controller_conn == Some(conn_id))
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        running.last_action = Instant::now();
        self.state.send_modify(|s| {
            s.control.mode = if private {
                ControlMode::Private
            } else {
                ControlMode::Human
            };
            s.control.controller_conn = Some(conn_id);
            s.control.controller_id = Some(controller_id);
            s.control.lease_id = Some(lease_id);
            s.control.lease_expires_at = Some(expires_at);
            s.control.private = private;
            s.control.resume_requires_origin_confirm |= private;
            if private {
                s.frame = None;
                s.agent_action = AgentActionSnapshot::default();
            }
            s.updated_at = now;
        });
        if private {
            *self.observed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        Ok(self.state.borrow().clone())
    }

    pub async fn heartbeat_control(
        &self,
        conn_id: u64,
        lease_id: &str,
    ) -> Result<chrono::DateTime<chrono::Utc>, HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        self.expire_lease_if_needed().await;
        let mut live = self.live.lock().await;
        let Some(running) = live.as_mut() else {
            return Err(HandoffError::NotRunning);
        };
        let cur = self.state.borrow().clone();
        if cur.control.controller_conn != Some(conn_id)
            || cur.control.lease_id.as_deref() != Some(lease_id)
        {
            return Err(HandoffError::ControlNotHeld);
        }
        let now = chrono::Utc::now();
        let expires_at = now + chrono::Duration::seconds(self.config.control_lease_seconds as i64);
        running.last_action = Instant::now();
        self.state.send_modify(|s| {
            s.control.lease_expires_at = Some(expires_at);
            s.updated_at = now;
        });
        Ok(expires_at)
    }

    pub async fn return_control(
        &self,
        conn_id: u64,
        lease_id: &str,
        resume: bool,
        confirmed_origin: Option<&str>,
    ) -> Result<BrowserUpdate, HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        self.expire_lease_if_needed().await;
        let mut live = self.live.lock().await;
        let cur = self.state.borrow().clone();
        if cur.control.controller_conn != Some(conn_id)
            || cur.control.lease_id.as_deref() != Some(lease_id)
        {
            return Err(HandoffError::ControlNotHeld);
        }
        if resume && cur.control.resume_requires_origin_confirm {
            let live_origin = match live.as_ref() {
                Some(running) => self.live_verified_origin(running).await,
                None => None,
            };
            if !origins_match(live_origin.as_deref(), confirmed_origin) {
                return Err(HandoffError::OriginMismatch {
                    current_origin: live_origin,
                });
            }
        }
        if let Some(running) = live.as_mut() {
            running.last_action = Instant::now();
            if let Some((_, paths)) = self.active_profile_for_bound_owner() {
                checkpoint_cookies(&running.chrome.page, &paths.cookies_file).await;
            }
        }
        if resume {
            self.reset_agent_steps();
        }
        let now = chrono::Utc::now();
        self.state.send_modify(|s| {
            s.control.controller_conn = None;
            s.control.controller_id = None;
            s.control.lease_id = None;
            s.control.lease_expires_at = None;
            s.control.private = false;
            if resume {
                s.control.mode = ControlMode::Agent;
                s.control.resume_requires_origin_confirm = false;
            } else {
                s.control.mode = ControlMode::Paused;
            }
            if cur.control.private {
                s.frame = None;
            }
            s.updated_at = now;
        });
        Ok(self.state.borrow().clone())
    }

    pub async fn resume_control(
        &self,
        confirmed_origin: Option<&str>,
    ) -> Result<BrowserUpdate, HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        self.expire_lease_if_needed().await;
        let mut live = self.live.lock().await;
        let cur = self.state.borrow().clone();
        let Some(running) = live.as_mut() else {
            return Err(HandoffError::NotRunning);
        };
        if cur.browser_generation.is_none() {
            return Err(HandoffError::NotRunning);
        }
        if cur.control.lease_id.is_some() {
            return Err(HandoffError::ControlHeld);
        }
        if cur.control.resume_requires_origin_confirm {
            let live_origin = self.live_verified_origin(running).await;
            if !origins_match(live_origin.as_deref(), confirmed_origin) {
                return Err(HandoffError::OriginMismatch {
                    current_origin: live_origin,
                });
            }
        }
        running.last_action = Instant::now();
        self.reset_agent_steps();
        let now = chrono::Utc::now();
        self.state.send_modify(|s| {
            s.control.mode = ControlMode::Agent;
            s.control.private = false;
            s.control.resume_requires_origin_confirm = false;
            s.frame = None;
            s.updated_at = now;
        });
        Ok(self.state.borrow().clone())
    }

    pub async fn release_connection(&self, conn_id: u64) {
        let _live = self.live.lock().await;
        let now = chrono::Utc::now();
        self.state.send_if_modified(|s| {
            if s.control.controller_conn != Some(conn_id) {
                return false;
            }
            s.control.controller_conn = None;
            s.control.controller_id = None;
            s.control.lease_id = None;
            s.control.lease_expires_at = None;
            s.control.private = false;
            s.control.mode = ControlMode::Paused;
            s.frame = None;
            s.updated_at = now;
            true
        });
    }

    pub async fn expire_lease_if_needed(&self) {
        let expired = self
            .state
            .borrow()
            .control
            .lease_expires_at
            .is_some_and(|exp| exp <= chrono::Utc::now());
        if !expired {
            return;
        }
        let _live = self.live.lock().await;
        let now = chrono::Utc::now();
        self.state.send_if_modified(|s| {
            if !s.control.lease_expires_at.is_some_and(|exp| exp <= now) {
                return false;
            }
            s.control.controller_conn = None;
            s.control.controller_id = None;
            s.control.lease_id = None;
            s.control.lease_expires_at = None;
            s.control.private = false;
            s.control.mode = ControlMode::Paused;
            s.frame = None;
            s.updated_at = now;
            true
        });
    }

    pub async fn send_input(
        &self,
        conn_id: u64,
        lease_id: &str,
        browser_gen: u64,
        page_gen: u64,
        viewport: FrameViewport,
        event: &BrowserInputEvent,
    ) -> Result<(), HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        self.expire_lease_if_needed().await;
        let page = {
            let mut live = self.live.lock().await;
            let Some(running) = live.as_mut() else {
                return Err(HandoffError::NotRunning);
            };
            let cur = self.state.borrow().clone();
            if cur.control.controller_conn != Some(conn_id)
                || cur.control.lease_id.as_deref() != Some(lease_id)
            {
                return Err(HandoffError::ControlNotHeld);
            }
            if cur.browser_generation != Some(browser_gen)
                || cur.page_generation != Some(page_gen)
                || cur.viewport.as_ref() != Some(&viewport)
            {
                return Err(HandoffError::StaleFrame);
            }
            running.last_action = Instant::now();
            running.chrome.page.clone()
        };
        dispatch_cdp_input(&page, &viewport, event).await
    }

    pub async fn set_remember_login(
        &self,
        owner_subject: &str,
        remember: bool,
    ) -> Result<(bool, Option<chrono::DateTime<chrono::Utc>>, BrowserUpdate), HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        if !self.bind_owner(owner_subject) {
            return Err(HandoffError::RememberLoginUnavailable);
        }
        let Some(store) = &self.profiles else {
            return Err(HandoffError::RememberLoginUnavailable);
        };
        if !store.is_isolated_from(&self.binding) {
            return Err(HandoffError::RememberLoginUnavailable);
        }
        let live = self.live.lock().await;
        let (rem, exp) = if remember {
            let paths = store.enable(
                &self.binding,
                owner_subject,
                self.config.remembered_login_ttl_days,
            )?;
            if let Some(running) = live.as_ref() {
                checkpoint_cookies(&running.chrome.page, &paths.cookies_file).await;
            }
            (true, Some(paths.expires_at))
        } else {
            store.forget(&self.binding, owner_subject);
            (false, None)
        };
        drop(live);
        let now = chrono::Utc::now();
        self.state.send_modify(|s| {
            s.control.remember_login = rem;
            s.control.remember_login_expires_at = exp;
            s.updated_at = now;
        });
        Ok((rem, exp, self.state.borrow().clone()))
    }

    pub async fn forget(&self, owner_subject: &str) -> Result<BrowserUpdate, HandoffError> {
        if !self.config.handoff_enabled {
            return Err(HandoffError::Disabled);
        }
        if !self.bind_owner(owner_subject) {
            return Err(HandoffError::RememberLoginUnavailable);
        }
        self.forgotten_epoch.fetch_add(1, Ordering::AcqRel);
        let clean = BrowserUpdate::idle(None);
        {
            let mut live = self.live.lock().await;
            self.state.send_replace(clean.clone());
            if let Some(running) = live.take() {
                running.chrome.shutdown().await;
            }
        }
        if let Some(store) = &self.profiles {
            store.forget(&self.binding, owner_subject);
        }
        Ok(clean)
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
    let mut tick: u64 = 0;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tick = tick.wrapping_add(1);
        let Some(owner) = browser.upgrade() else {
            break;
        };
        owner.expire_lease_if_needed().await;
        if tick % 2 == 1 {
            continue;
        }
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
            if let Some((_, paths)) = owner.active_profile_for_bound_owner() {
                checkpoint_cookies(&running.chrome.page, &paths.cookies_file).await;
            }
            let prev = owner.state.borrow().clone();
            owner
                .state
                .send_replace(BrowserUpdate::idle_preserving_remember(reason, &prev));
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

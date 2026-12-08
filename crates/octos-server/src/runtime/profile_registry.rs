//! Unified per-`AppState` registry of [`ProfileRuntime`] instances.
//!
//! Replaces the split between immutable startup `AppState.profiles` and
//! process-global `OnceLock` caches in `ui_protocol_transport.rs`. Every
//! runtime lookup, cold bootstrap, skill-layer rebuild, and REST/WS profile
//! invalidation goes through this single owner, restoring test isolation across
//! concurrent `AppState` instances and ensuring REST and WS mutations observe
//! the exact same invalidation generation.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use super::profile::{ProfileRuntime, RetiredProfileRuntime};

/// Lightweight host-level template values preserved from a startup profile so
/// replacement bootstraps inherit startup plugin/voice policy without keeping
/// the superseded `Arc<ProfileRuntime>` (and its background services) alive.
#[derive(Clone)]
#[cfg_attr(not(feature = "api"), allow(dead_code))]
pub struct StartupProfileTemplate {
    pub plugins: crate::config::PluginsConfig,
    pub voice: crate::config::VoiceConfig,
}

/// Single source of truth for active [`ProfileRuntime`] instances owned by one
/// `AppState`.
pub struct ProfileRuntimeRegistry {
    /// Profiles assembled eagerly during process startup. Removed on
    /// [`Self::invalidate`] so deleting or replacing a startup profile drops
    /// its `Arc<ProfileRuntime>` (and background cron / memory-refresh handles)
    /// rather than leaking them for the lifetime of the server.
    startup: RwLock<HashMap<String, Arc<ProfileRuntime>>>,
    /// Lightweight host policy templates copied from startup profiles.
    startup_templates: RwLock<HashMap<String, StartupProfileTemplate>>,
    /// Dynamically bootstrapped or rebuilt runtimes.
    live: RwLock<HashMap<String, Arc<ProfileRuntime>>>,
    /// Per-profile invalidation generations. Generation `0` means no
    /// post-startup invalidation has occurred yet.
    generations: RwLock<HashMap<String, u64>>,
    /// Monotonic counter incremented on every invalidation across any profile.
    global_generation: AtomicU64,
    /// Stores detached from retired runtimes so a replacement bootstrap can
    /// reuse open single-writer handles (such as `episodes.redb`) while
    /// in-flight turns finish.
    retired: Mutex<HashMap<String, RetiredProfileRuntime>>,
    /// Per-profile async mutex serializing cold bootstraps and invalidations
    /// (pruned automatically when no waiters hold a strong `Arc`).
    bootstrap_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    /// Last redacted bootstrap failure per profile so `runtime_unavailable`
    /// errors report the real root cause instead of an opaque fallback.
    bootstrap_errors: RwLock<HashMap<String, String>>,
}

impl Default for ProfileRuntimeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProfileRuntimeRegistry {
    pub fn new() -> Self {
        Self::from_startup(HashMap::new())
    }

    pub fn from_startup(startup: HashMap<String, Arc<ProfileRuntime>>) -> Self {
        let templates = startup
            .iter()
            .map(|(id, runtime)| {
                (
                    id.clone(),
                    StartupProfileTemplate {
                        plugins: runtime.config.plugins.clone(),
                        voice: runtime.voice.clone(),
                    },
                )
            })
            .collect();
        Self {
            startup: RwLock::new(startup),
            startup_templates: RwLock::new(templates),
            live: RwLock::new(HashMap::new()),
            generations: RwLock::new(HashMap::new()),
            global_generation: AtomicU64::new(0),
            retired: Mutex::new(HashMap::new()),
            bootstrap_locks: Mutex::new(HashMap::new()),
            bootstrap_errors: RwLock::new(HashMap::new()),
        }
    }

    /// Record the latest bootstrap failure for `profile_id` (secret-redacted).
    pub fn record_bootstrap_error(&self, profile_id: impl Into<String>, error: &str) {
        let sanitized = octos_core::secret_redaction::redact_secrets_in_text(error).into_owned();
        self.bootstrap_errors
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(profile_id.into(), sanitized);
    }

    /// Return the latest recorded bootstrap failure for `profile_id`, if any.
    #[cfg(feature = "api")]
    pub fn bootstrap_error(&self, profile_id: &str) -> Option<String> {
        self.bootstrap_errors
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .cloned()
    }

    fn clear_bootstrap_error(&self, profile_id: &str) {
        self.bootstrap_errors
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id);
    }

    /// Register a startup profile before the owning `AppState` is wrapped in `Arc`.
    pub fn insert(&mut self, profile_id: String, runtime: Arc<ProfileRuntime>) {
        self.startup_templates
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                profile_id.clone(),
                StartupProfileTemplate {
                    plugins: runtime.config.plugins.clone(),
                    voice: runtime.voice.clone(),
                },
            );
        self.clear_bootstrap_error(&profile_id);
        self.startup
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(profile_id, runtime);
    }

    /// Resolve the current runtime for `profile_id`: live dynamic entry first,
    /// falling back to the startup entry only while generation == 0.
    pub fn get(&self, profile_id: &str) -> Option<Arc<ProfileRuntime>> {
        if let Some(runtime) = self
            .live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .cloned()
        {
            return Some(runtime);
        }
        self.current_startup(profile_id)
    }

    /// Return the startup entry only if this profile has not been invalidated
    /// since startup (generation == 0).
    pub fn current_startup(&self, profile_id: &str) -> Option<Arc<ProfileRuntime>> {
        if self.generation(profile_id) > 0 {
            return None;
        }
        self.startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .cloned()
    }

    /// Return the lightweight startup plugin/voice template for replacement
    /// bootstraps without retaining the old `Arc<ProfileRuntime>`.
    #[cfg(feature = "api")]
    pub fn startup_template(&self, profile_id: &str) -> Option<StartupProfileTemplate> {
        self.startup_templates
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .cloned()
    }

    /// Return true when `runtime` is still the active startup instance for
    /// `profile_id`.
    #[cfg(feature = "api")]
    pub fn is_startup_instance(&self, profile_id: &str, runtime: &Arc<ProfileRuntime>) -> bool {
        self.startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .is_some_and(|pinned| Arc::ptr_eq(pinned, runtime))
    }

    /// Return the currently cached live entry without falling back to startup.
    pub fn live_get(&self, profile_id: &str) -> Option<Arc<ProfileRuntime>> {
        self.live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .cloned()
    }

    pub fn contains_key(&self, profile_id: &str) -> bool {
        self.get(profile_id).is_some()
    }

    pub fn contains_startup(&self, profile_id: &str) -> bool {
        self.startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(profile_id)
    }

    pub fn is_empty(&self) -> bool {
        if !self
            .live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
        {
            return false;
        }
        let startup = self
            .startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generations = self
            .generations
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !startup
            .keys()
            .any(|id| generations.get(id).copied().unwrap_or(0) == 0)
    }

    /// All currently active profile IDs (live dynamic + uninvalidated startup).
    pub fn keys(&self) -> Vec<String> {
        let live = self
            .live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let startup = self
            .startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generations = self
            .generations
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        for key in live.keys() {
            if seen.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
        for key in startup.keys() {
            if generations.get(key).copied().unwrap_or(0) == 0 && seen.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
        keys
    }

    /// All currently active `(profile_id, Arc<ProfileRuntime>)` entries.
    pub fn entries(&self) -> Vec<(String, Arc<ProfileRuntime>)> {
        let live = self
            .live
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let startup = self
            .startup
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generations = self
            .generations
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (key, runtime) in live.iter() {
            if seen.insert(key.clone()) {
                out.push((key.clone(), runtime.clone()));
            }
        }
        for (key, runtime) in startup.iter() {
            if generations.get(key).copied().unwrap_or(0) == 0 && seen.insert(key.clone()) {
                out.push((key.clone(), runtime.clone()));
            }
        }
        out
    }

    /// All currently active [`ProfileRuntime`] handles.
    pub fn values(&self) -> Vec<Arc<ProfileRuntime>> {
        self.entries()
            .into_iter()
            .map(|(_, runtime)| runtime)
            .collect()
    }

    pub fn generation(&self, profile_id: &str) -> u64 {
        self.generations
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(profile_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn global_generation(&self) -> u64 {
        self.global_generation.load(Ordering::Acquire)
    }

    /// Return the per-profile async lock serializing cold bootstraps and
    /// retirement/invalidation.
    pub fn bootstrap_lock(&self, profile_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .bootstrap_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(profile_id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(profile_id.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Bump the generation for `profile_id`, evict any live runtime, and retire
    /// the evicted (or first-time startup) runtime's stores so a subsequent
    /// bootstrap can inherit open single-writer handles.
    pub fn invalidate(&self, profile_id: &str) -> u64 {
        let new_generation = {
            let mut generations = self
                .generations
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = generations.entry(profile_id.to_owned()).or_insert(0);
            *entry += 1;
            *entry
        };
        self.global_generation.fetch_add(1, Ordering::AcqRel);
        let removed_live = self
            .live
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id);
        let removed_startup = self
            .startup
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id);
        self.clear_bootstrap_error(profile_id);
        if let Some(removed) = removed_live {
            self.retire(profile_id, &removed);
        } else if let Some(startup) = removed_startup {
            self.retire(profile_id, &startup);
        }
        new_generation
    }

    /// Drop any retired handles and startup templates for a permanently deleted
    /// profile so background services (`cron_service`, `memory_refresh`) owned
    /// by the deleted profile's runtime are stopped and freed immediately.
    pub fn drop_retired(&self, profile_id: &str) {
        self.retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id);
        self.startup_templates
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id);
        self.clear_bootstrap_error(profile_id);
    }

    fn retire(&self, profile_id: &str, runtime: &ProfileRuntime) {
        self.retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(profile_id.to_owned(), runtime.retire());
    }

    #[cfg(feature = "api")]
    pub(crate) fn take_retired(&self, profile_id: &str) -> Option<RetiredProfileRuntime> {
        self.retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(profile_id)
    }

    #[cfg(feature = "api")]
    pub(crate) fn restore_retired(&self, profile_id: &str, retired: RetiredProfileRuntime) {
        self.retired
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(profile_id.to_owned())
            .or_insert(retired);
    }

    /// Insert `runtime` under `profile_id` only while `generation` is still
    /// current. Returns `false` when a concurrent invalidation bumped the
    /// generation while the bootstrap was in flight.
    pub fn insert_if_current(
        &self,
        profile_id: &str,
        generation: u64,
        runtime: Arc<ProfileRuntime>,
    ) -> bool {
        let mut live = self
            .live
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.generation(profile_id) != generation {
            return false;
        }
        live.entry(profile_id.to_owned()).or_insert(runtime);
        self.clear_bootstrap_error(profile_id);
        true
    }

    /// Replace an existing cached runtime in place (e.g., after a skill-layer
    /// rebuild) only if `generation` is unchanged and pointer identity still
    /// matches `base`.
    pub fn replace_if_current(
        &self,
        profile_id: &str,
        generation: u64,
        base: &Arc<ProfileRuntime>,
        base_is_startup_pinned: bool,
        runtime: Arc<ProfileRuntime>,
    ) -> bool {
        let mut live = self
            .live
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.generation(profile_id) != generation {
            return false;
        }
        match live.get(profile_id) {
            Some(cached) if !Arc::ptr_eq(cached, base) => return false,
            Some(_) => {}
            None if !base_is_startup_pinned => return false,
            None => {}
        }
        live.insert(profile_id.to_owned(), runtime);
        self.clear_bootstrap_error(profile_id);
        true
    }
}

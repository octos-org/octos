//! Isolated per-session persistent browser profiles and cookie checkpoints (`UPCR-2026-R4F92D6A1`).
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::network::{Cookie, CookieParam, TimeSinceEpoch};
use chromiumoxide::cdp::browser_protocol::storage::{GetCookiesParams, SetCookiesParams};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::handoff::HandoffError;
use super::managed::BrowserBinding;
use super::view::paths_overlap;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProfileEntry {
    profile: String,
    session: String,
    workspace: PathBuf,
    store: PathBuf,
    profile_key: String,
    owner_subject: String,
    created_at: DateTime<Utc>,
    last_used_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    #[serde(default)]
    tombstoned: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct ProfileIndex {
    entries: HashMap<String, ProfileEntry>,
}

pub struct PersistentProfilePaths {
    pub chrome_dir: PathBuf,
    pub cookies_file: PathBuf,
    pub expires_at: DateTime<Utc>,
}

pub struct PersistentProfileStore {
    root: PathBuf,
    index: StdMutex<ProfileIndex>,
}

fn binding_key(b: &BrowserBinding) -> String {
    let ws = dunce::canonicalize(&b.workspace).unwrap_or_else(|_| b.workspace.clone());
    let st = dunce::canonicalize(&b.store).unwrap_or_else(|_| b.store.clone());
    format!(
        "{}\0{}\0{}\0{}",
        b.profile,
        b.session,
        ws.to_string_lossy(),
        st.to_string_lossy()
    )
}

fn set_private_dir_mode(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl PersistentProfileStore {
    pub fn open(root: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(root.join("profiles"))?;
        set_private_dir_mode(&root)?;
        set_private_dir_mode(&root.join("profiles"))?;
        let index_path = root.join("index.json");
        let parsed = std::fs::read_to_string(&index_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<ProfileIndex>(&raw).ok())
            .unwrap_or_default();
        let store = Self {
            root,
            index: StdMutex::new(parsed),
        };
        store.sweep_expired_and_tombstones();
        Ok(store)
    }

    pub fn is_isolated_from(&self, binding: &BrowserBinding) -> bool {
        !paths_overlap(&self.root, &binding.workspace) && !paths_overlap(&self.root, &binding.store)
    }

    fn profile_dir(&self, key: &str) -> PathBuf {
        self.root.join("profiles").join(key)
    }

    fn save_index(&self, idx: &ProfileIndex) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(idx)
            .map_err(|e| std::io::Error::other(format!("serialize profile index: {e}")))?;
        write_private_bytes(&self.root.join("index.json"), &bytes)
    }

    pub fn sweep_expired_and_tombstones(&self) {
        let now = Utc::now();
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        let mut remove_keys = Vec::new();
        for (k, entry) in idx.entries.iter_mut() {
            if entry.tombstoned || entry.expires_at <= now {
                if !entry.tombstoned {
                    entry.tombstoned = true;
                    changed = true;
                }
                let dir = self.profile_dir(&entry.profile_key);
                if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                    remove_keys.push(k.clone());
                    changed = true;
                }
            }
        }
        for k in remove_keys {
            idx.entries.remove(&k);
        }
        if changed {
            let _ = self.save_index(&idx);
        }
    }

    pub fn can_use(&self, binding: &BrowserBinding, owner_subject: &str) -> bool {
        if owner_subject.is_empty() || !self.is_isolated_from(binding) {
            return false;
        }
        self.sweep_expired_and_tombstones();
        let key = binding_key(binding);
        let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        match idx.entries.get(&key) {
            Some(entry) if !entry.tombstoned && entry.expires_at > Utc::now() => {
                entry.owner_subject == owner_subject
            }
            _ => true,
        }
    }

    pub fn lookup_active(
        &self,
        binding: &BrowserBinding,
        owner_subject: &str,
    ) -> Option<PersistentProfilePaths> {
        if owner_subject.is_empty() || !self.is_isolated_from(binding) {
            return None;
        }
        self.sweep_expired_and_tombstones();
        let key = binding_key(binding);
        let idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let entry = idx.entries.get(&key)?;
        if entry.tombstoned
            || entry.expires_at <= Utc::now()
            || entry.owner_subject != owner_subject
        {
            return None;
        }
        let base = self.profile_dir(&entry.profile_key);
        Some(PersistentProfilePaths {
            chrome_dir: base.join("chrome-data"),
            cookies_file: base.join("cookies.json"),
            expires_at: entry.expires_at,
        })
    }

    pub fn enable(
        &self,
        binding: &BrowserBinding,
        owner_subject: &str,
        ttl_days: u64,
    ) -> Result<PersistentProfilePaths, HandoffError> {
        if owner_subject.is_empty() || !self.is_isolated_from(binding) {
            return Err(HandoffError::RememberLoginUnavailable);
        }
        self.sweep_expired_and_tombstones();
        let now = Utc::now();
        let expires_at = now + ChronoDuration::days(ttl_days as i64);
        let key = binding_key(binding);
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let profile_key = match idx.entries.get_mut(&key) {
            Some(existing) if !existing.tombstoned && existing.expires_at > now => {
                if existing.owner_subject != owner_subject {
                    return Err(HandoffError::RememberLoginUnavailable);
                }
                existing.last_used_at = now;
                existing.expires_at = expires_at;
                existing.profile_key.clone()
            }
            _ => {
                let new_key = Uuid::new_v4().simple().to_string();
                let ws = dunce::canonicalize(&binding.workspace)
                    .unwrap_or_else(|_| binding.workspace.clone());
                let st =
                    dunce::canonicalize(&binding.store).unwrap_or_else(|_| binding.store.clone());
                idx.entries.insert(
                    key,
                    ProfileEntry {
                        profile: binding.profile.clone(),
                        session: binding.session.clone(),
                        workspace: ws,
                        store: st,
                        profile_key: new_key.clone(),
                        owner_subject: owner_subject.to_owned(),
                        created_at: now,
                        last_used_at: now,
                        expires_at,
                        tombstoned: false,
                    },
                );
                new_key
            }
        };
        let base = self.profile_dir(&profile_key);
        let chrome_dir = base.join("chrome-data");
        std::fs::create_dir_all(&chrome_dir)
            .and_then(|()| set_private_dir_mode(&base))
            .and_then(|()| set_private_dir_mode(&chrome_dir))
            .and_then(|()| self.save_index(&idx))
            .map_err(|_| HandoffError::RememberLoginUnavailable)?;
        Ok(PersistentProfilePaths {
            chrome_dir,
            cookies_file: base.join("cookies.json"),
            expires_at,
        })
    }

    pub fn touch(&self, binding: &BrowserBinding, owner_subject: &str, ttl_days: u64) -> bool {
        if owner_subject.is_empty() {
            return false;
        }
        let key = binding_key(binding);
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        if let Some(entry) = idx.entries.get_mut(&key)
            && !entry.tombstoned
            && entry.expires_at > now
            && entry.owner_subject == owner_subject
        {
            entry.last_used_at = now;
            entry.expires_at = now + ChronoDuration::days(ttl_days as i64);
            let _ = self.save_index(&idx);
            return true;
        }
        false
    }

    pub fn forget(&self, binding: &BrowserBinding, owner_subject: &str) -> bool {
        if owner_subject.is_empty() {
            return false;
        }
        let key = binding_key(binding);
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = idx.entries.get_mut(&key) else {
            return false;
        };
        if entry.owner_subject != owner_subject {
            return false;
        }
        entry.tombstoned = true;
        let dir = self.profile_dir(&entry.profile_key);
        let _ = self.save_index(&idx);
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            idx.entries.remove(&key);
            let _ = self.save_index(&idx);
        }
        true
    }

    pub fn forget_session(&self, profile: &str, session: &str, store: &Path) {
        let canon_store = dunce::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
        let mut idx = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<String> = idx
            .entries
            .iter()
            .filter(|(_, e)| {
                e.profile == profile
                    && e.session == session
                    && (e.store == store || e.store == canon_store)
            })
            .map(|(k, _)| k.clone())
            .collect();
        if matching.is_empty() {
            return;
        }
        for k in &matching {
            if let Some(entry) = idx.entries.get_mut(k) {
                entry.tombstoned = true;
            }
        }
        let _ = self.save_index(&idx);
        for k in matching {
            if let Some(entry) = idx.entries.get(&k) {
                let dir = self.profile_dir(&entry.profile_key);
                if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                    idx.entries.remove(&k);
                }
            }
        }
        let _ = self.save_index(&idx);
    }
}

fn cookie_to_param(c: Cookie) -> CookieParam {
    let mut b = CookieParam::builder()
        .name(c.name)
        .value(c.value)
        .domain(c.domain)
        .path(c.path)
        .secure(c.secure)
        .http_only(c.http_only);
    if let Some(ss) = c.same_site {
        b = b.same_site(ss);
    }
    if c.expires > 0.0 {
        b = b.expires(TimeSinceEpoch::new(c.expires));
    }
    b.build().expect("cookie name and value present")
}

pub async fn checkpoint_cookies(page: &Page, cookies_file: &Path) {
    let Ok(resp) = page.execute(GetCookiesParams::default()).await else {
        return;
    };
    let params: Vec<CookieParam> = resp
        .result
        .cookies
        .into_iter()
        .map(cookie_to_param)
        .collect();
    if let Ok(bytes) = serde_json::to_vec(&params) {
        let _ = write_private_bytes(cookies_file, &bytes);
    }
}

pub async fn restore_cookies(page: &Page, cookies_file: &Path) {
    let Ok(raw) = std::fs::read(cookies_file) else {
        return;
    };
    let Ok(params) = serde_json::from_slice::<Vec<CookieParam>>(&raw) else {
        return;
    };
    if !params.is_empty() {
        let _ = page.execute(SetCookiesParams::new(params)).await;
    }
}

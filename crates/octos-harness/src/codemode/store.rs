//! Session-scoped bounded key-value store exposed to `run_code` as `store(k, v)` / `load(k)`.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;

pub const MAX_KEY_BYTES: usize = 128;
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct StoreInner {
    entries: HashMap<String, (String, usize)>,
    total_bytes: usize,
}

/// Bounded in-memory scratch store persisting across `run_code` calls within a session.
#[derive(Default)]
pub struct CodeModeStore {
    inner: Mutex<StoreInner>,
}

impl CodeModeStore {
    pub fn store(&self, key: &str, value: &Value) -> Result<(), String> {
        let key = key.trim();
        if key.is_empty() || key.len() > MAX_KEY_BYTES {
            return Err(format!("store key must be 1..={MAX_KEY_BYTES} bytes"));
        }
        let serialized = serde_json::to_string(value)
            .map_err(|e| format!("failed to serialize store value: {e}"))?;
        let val_bytes = serialized.len();
        if val_bytes > MAX_VALUE_BYTES {
            return Err(format!(
                "store value for `{key}` ({val_bytes} bytes) exceeds {MAX_VALUE_BYTES}-byte limit"
            ));
        }

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let old_bytes = guard.entries.get(key).map_or(0, |(_, len)| *len);
        let next_total = guard
            .total_bytes
            .saturating_sub(old_bytes)
            .saturating_add(val_bytes);
        if next_total > MAX_TOTAL_BYTES {
            return Err(format!(
                "session store capacity exceeded ({next_total} > {MAX_TOTAL_BYTES} bytes)"
            ));
        }
        guard
            .entries
            .insert(key.to_string(), (serialized, val_bytes));
        guard.total_bytes = next_total;
        Ok(())
    }

    pub fn load(&self, key: &str) -> Option<Value> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (serialized, _) = guard.entries.get(key.trim())?;
        serde_json::from_str(serialized).ok()
    }

    pub fn keys(&self) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut keys: Vec<String> = guard.entries.keys().cloned().collect();
        keys.sort();
        keys
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.total_bytes = 0;
    }
}

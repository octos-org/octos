//! Per-session construction fencing.
//!
//! A ticket belongs to one construction generation. Delete acquires the key's
//! write lock for its whole cleanup, cancels the current ticket, and rejects
//! replacement registration without waiting for cleanup I/O. A stale ticket is
//! never made live again.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use octos_core::SessionKey;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock, RwLockReadGuard};

#[derive(Default)]
struct KeyFence {
    gate: Arc<RwLock<()>>,
    deleting: AtomicUsize,
    tickets: Mutex<Vec<Weak<ConstructionTicket>>>,
}

fn key_fence(key: &SessionKey) -> Arc<KeyFence> {
    static FENCES: OnceLock<Mutex<HashMap<String, Weak<KeyFence>>>> = OnceLock::new();
    let mut fences = FENCES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    fences.retain(|_, fence| fence.strong_count() > 0);
    if let Some(fence) = fences.get(&key.0).and_then(Weak::upgrade) {
        return fence;
    }
    let fence = Arc::new(KeyFence::default());
    fences.insert(key.0.clone(), Arc::downgrade(&fence));
    fence
}

/// One construction generation. `read_stage` is synchronous because real
/// factories run on the blocking pool. Delete waits only for the current write
/// stage, never for the whole factory.
pub struct ConstructionTicket {
    fence: Arc<KeyFence>,
    cancelled: AtomicBool,
}

impl ConstructionTicket {
    /// Register before releasing the caller's admission guard. Returns `None`
    /// immediately while deletion is pending or owns the key; never waits for
    /// deletion filesystem I/O on the gateway dispatcher.
    pub async fn register(key: &SessionKey) -> Option<Arc<Self>> {
        let fence = key_fence(key);
        // The gateway dispatcher must never park behind deletion's filesystem
        // cleanup. A waiting writer also means deletion is in progress, so a
        // failed try_read is a retryable refusal, never permission to construct.
        let _read = fence.gate.try_read().ok()?;
        if fence.deleting.load(Ordering::Acquire) != 0 {
            return None;
        }
        let ticket = Arc::new(Self {
            fence: fence.clone(),
            cancelled: AtomicBool::new(false),
        });
        fence
            .tickets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(Arc::downgrade(&ticket));
        Some(ticket)
    }

    /// Hold a read guard for one synchronous side-effect stage.
    pub fn read_stage(&self) -> Option<RwLockReadGuard<'_, ()>> {
        let guard = self.fence.gate.blocking_read();
        if self.cancelled.load(Ordering::Acquire)
            || self.fence.deleting.load(Ordering::Acquire) != 0
        {
            None
        } else {
            Some(guard)
        }
    }

    /// Cancel this generation without cancelling a later replacement.
    pub async fn cancel(&self) {
        let _write = self.fence.gate.write().await;
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.fence.deleting.load(Ordering::Acquire) != 0
    }
}

/// Holds deletion exclusion for the complete filesystem/registry cleanup.
pub(crate) struct ConstructionDeletion {
    fence: Arc<KeyFence>,
    write: Option<OwnedRwLockWriteGuard<()>>,
}

impl Drop for ConstructionDeletion {
    fn drop(&mut self) {
        self.fence.deleting.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Cancel every live construction and exclude replacements until the returned
/// guard is dropped. All delete/mutation entry points must hold this guard for
/// their entire cleanup, not only while setting a flag.
pub(crate) async fn begin_session_deletion(key: &SessionKey) -> ConstructionDeletion {
    let fence = key_fence(key);
    fence.deleting.fetch_add(1, Ordering::AcqRel);
    let mut deletion = ConstructionDeletion { fence, write: None };
    deletion.write = Some(deletion.fence.gate.clone().write_owned().await);
    let mut tickets = deletion
        .fence
        .tickets
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for ticket in tickets.drain(..).filter_map(|ticket| ticket.upgrade()) {
        ticket.cancelled.store(true, Ordering::Release);
    }
    drop(tickets);
    deletion
}

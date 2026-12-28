use std::{
    collections::{HashMap, VecDeque},
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
};

use tokio::sync::oneshot;

pub(super) const OUTPUT_BYTES: usize = 24_000;
// Without a spill file this buffer is the only copy available to the caller.
pub(super) const NO_SPILL_OUTPUT_BYTES: usize = 48_000;
pub(super) const MAX_SPILL_BYTES: usize = 8 * 1024 * 1024;
pub(super) const SPILL_QUEUE_CAPACITY: usize = 64;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct SpillRegistryInner {
    closed: bool,
    files: Vec<PathBuf>,
}

/// Shared registry of spill logs owned by a `Commands` instance and its active jobs.
/// Closing removes all registered files immediately and deletes any late registrations
/// from still-draining capture tasks; dropping the last `Arc` sweeps any stragglers.
#[derive(Default)]
pub(super) struct SpillRegistry {
    inner: Mutex<SpillRegistryInner>,
}

impl SpillRegistry {
    fn register(&self, path: PathBuf) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            drop(inner);
            let _ = std::fs::remove_file(path);
            return false;
        }
        inner.files.push(path);
        true
    }

    pub(super) fn close_and_clean(&self) {
        let files = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.closed = true;
            std::mem::take(&mut inner.files)
        };
        for path in files {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for SpillRegistry {
    fn drop(&mut self) {
        self.close_and_clean();
    }
}

pub(super) const SPILL_PENDING: u8 = 0;
pub(super) const SPILL_CONFIRMED: u8 = 1;
pub(super) const SPILL_CAPPED: u8 = 2;
pub(super) const SPILL_FAILED: u8 = 3;

pub(super) const SPILL_FAIL_NONE: u8 = 0;
pub(super) const SPILL_FAIL_IO: u8 = 1;
pub(super) const SPILL_FAIL_QUEUE_FULL: u8 = 2;
pub(super) const SPILL_FAIL_FLUSH_TIMEOUT: u8 = 3;
pub(super) const SPILL_FAIL_FLUSH_FAILED: u8 = 4;
pub(super) const SPILL_FAIL_REGISTRY_CLOSED: u8 = 5;

fn spill_fail_reason_label(code: u8) -> &'static str {
    match code {
        SPILL_FAIL_IO => "io_error",
        SPILL_FAIL_QUEUE_FULL => "queue_full",
        SPILL_FAIL_FLUSH_TIMEOUT => "flush_timeout",
        SPILL_FAIL_FLUSH_FAILED => "flush_failed",
        SPILL_FAIL_REGISTRY_CLOSED => "registry_closed",
        _ => "failed",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlushOutcome {
    Ok { capped: bool, written: usize },
    Failed,
}

enum SpillDataOp {
    Create {
        id: u64,
        path: PathBuf,
        registry: Arc<SpillRegistry>,
        data: Vec<u8>,
        status: Arc<SpillStatus>,
    },
    Write {
        id: u64,
        data: Vec<u8>,
    },
}

impl SpillDataOp {
    fn id(&self) -> u64 {
        match self {
            Self::Create { id, .. } | Self::Write { id, .. } => *id,
        }
    }
}

enum SpillControlOp {
    Flush(oneshot::Sender<FlushOutcome>),
    Abort,
}

pub(super) struct SpillStatus {
    pub(super) state: AtomicU8,
    pub(super) written: AtomicUsize,
    pub(super) fail_reason: AtomicU8,
}

impl SpillStatus {
    pub(super) fn new() -> Self {
        Self {
            state: AtomicU8::new(SPILL_PENDING),
            written: AtomicUsize::new(0),
            fail_reason: AtomicU8::new(SPILL_FAIL_NONE),
        }
    }

    pub(super) fn mark_failed(&self, reason: u8) {
        let _ = self.fail_reason.compare_exchange(
            SPILL_FAIL_NONE,
            reason,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.state.store(SPILL_FAILED, Ordering::Release);
    }

    pub(super) fn fail_reason_label(&self) -> &'static str {
        spill_fail_reason_label(self.fail_reason.load(Ordering::Acquire))
    }
}

struct OpenSpill {
    path: PathBuf,
    file: std::fs::File,
    written: usize,
    capped: bool,
    status: Arc<SpillStatus>,
}

struct SpillQueue {
    writes: VecDeque<SpillDataOp>,
    controls: HashMap<u64, SpillControlOp>,
    shutdown: bool,
    #[cfg(test)]
    pause_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
}

/// Shared background spill writer with a bounded data queue and an independent per-job
/// control map so `Abort`/`Flush` never drop under backpressure and FDs are always reclaimed.
pub(super) struct SpillWriter {
    capacity: usize,
    max_bytes: usize,
    queue: Mutex<SpillQueue>,
    notify: Condvar,
    open_count: AtomicUsize,
}

impl SpillWriter {
    pub(super) fn spawn(
        capacity: usize,
        max_bytes: usize,
        #[cfg(test)] pause_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    ) -> Option<Arc<Self>> {
        let writer = Arc::new(Self {
            capacity,
            max_bytes,
            queue: Mutex::new(SpillQueue {
                writes: VecDeque::new(),
                controls: HashMap::new(),
                shutdown: false,
                #[cfg(test)]
                pause_gate,
            }),
            notify: Condvar::new(),
            open_count: AtomicUsize::new(0),
        });
        let worker = writer.clone();
        std::thread::Builder::new()
            .name("octos-spill".into())
            .spawn(move || worker.run_loop())
            .ok()?;
        Some(writer)
    }

    pub(super) fn enqueue_create(
        &self,
        id: u64,
        path: PathBuf,
        registry: Arc<SpillRegistry>,
        data: Vec<u8>,
        status: Arc<SpillStatus>,
    ) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown || q.writes.len() >= self.capacity {
            return false;
        }
        q.writes.push_back(SpillDataOp::Create {
            id,
            path,
            registry,
            data,
            status,
        });
        self.notify.notify_one();
        true
    }

    pub(super) fn enqueue_write(&self, id: u64, data: Vec<u8>) -> bool {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown || q.writes.len() >= self.capacity {
            q.writes.retain(|op| op.id() != id);
            if let Some(SpillControlOp::Flush(tx)) = q.controls.insert(id, SpillControlOp::Abort) {
                let _ = tx.send(FlushOutcome::Failed);
            }
            self.notify.notify_one();
            return false;
        }
        q.writes.push_back(SpillDataOp::Write { id, data });
        self.notify.notify_one();
        true
    }

    pub(super) fn enqueue_flush(&self, id: u64) -> oneshot::Receiver<FlushOutcome> {
        let (tx, rx) = oneshot::channel();
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            let _ = tx.send(FlushOutcome::Failed);
            return rx;
        }
        if matches!(q.controls.get(&id), Some(SpillControlOp::Abort)) {
            let _ = tx.send(FlushOutcome::Failed);
            return rx;
        }
        if let Some(SpillControlOp::Flush(prev)) = q.controls.insert(id, SpillControlOp::Flush(tx))
        {
            let _ = prev.send(FlushOutcome::Failed);
        }
        self.notify.notify_one();
        rx
    }

    pub(super) fn abort(&self, id: u64) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.writes.retain(|op| op.id() != id);
        if let Some(SpillControlOp::Flush(tx)) = q.controls.insert(id, SpillControlOp::Abort) {
            let _ = tx.send(FlushOutcome::Failed);
        }
        self.notify.notify_one();
    }

    #[cfg(test)]
    pub(super) fn shutdown(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.shutdown = true;
        self.notify.notify_all();
    }

    #[cfg(test)]
    pub(super) fn open_files(&self) -> usize {
        self.open_count.load(Ordering::Acquire)
    }

    fn run_loop(&self) {
        let mut open: HashMap<u64, OpenSpill> = HashMap::new();
        loop {
            // Wait until work or shutdown arrives without holding the lock across the test gate.
            #[cfg(test)]
            let pause_gate = {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                while q.writes.is_empty() && q.controls.is_empty() && !q.shutdown {
                    q = self.notify.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                q.pause_gate.clone()
            };
            #[cfg(test)]
            if let Some(gate) = pause_gate {
                let (lock, cv) = &*gate;
                let mut paused = lock.lock().unwrap_or_else(|e| e.into_inner());
                while *paused {
                    paused = cv.wait(paused).unwrap_or_else(|e| e.into_inner());
                }
            }

            let mut aborts: Vec<u64> = Vec::new();
            let mut flushes: Vec<(u64, oneshot::Sender<FlushOutcome>)> = Vec::new();
            let mut next_write: Option<SpillDataOp> = None;

            {
                let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    // 1. Always drain Abort controls first (also purge any remaining writes for them).
                    let abort_ids: Vec<u64> = q
                        .controls
                        .iter()
                        .filter_map(|(&id, op)| matches!(op, SpillControlOp::Abort).then_some(id))
                        .collect();
                    for id in abort_ids {
                        q.writes.retain(|op| op.id() != id);
                        if matches!(q.controls.remove(&id), Some(SpillControlOp::Abort)) {
                            aborts.push(id);
                        }
                    }

                    // 2. Drain Flush controls whose writes have all been dequeued.
                    let ready_flush_ids: Vec<u64> = q
                        .controls
                        .iter()
                        .filter_map(|(&id, op)| {
                            (matches!(op, SpillControlOp::Flush(_))
                                && !q.writes.iter().any(|w| w.id() == id))
                            .then_some(id)
                        })
                        .collect();
                    for id in ready_flush_ids {
                        if let Some(SpillControlOp::Flush(tx)) = q.controls.remove(&id) {
                            flushes.push((id, tx));
                        }
                    }

                    if !aborts.is_empty() || !flushes.is_empty() {
                        break;
                    }
                    if let Some(op) = q.writes.pop_front() {
                        next_write = Some(op);
                        break;
                    }
                    if q.shutdown {
                        for (_, entry) in open.drain() {
                            drop(entry.file);
                            let _ = std::fs::remove_file(entry.path);
                        }
                        self.open_count.store(0, Ordering::Release);
                        return;
                    }
                    q = self.notify.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            }

            for id in aborts {
                // Only close and delete files this writer actually created via `create_new`;
                // never unlink an unowned/pre-existing path. Already-flushed files are cleaned
                // up by `SpillRegistry`.
                if let Some(entry) = open.remove(&id) {
                    entry.status.state.store(SPILL_FAILED, Ordering::Release);
                    drop(entry.file);
                    let _ = std::fs::remove_file(entry.path);
                    self.open_count.store(open.len(), Ordering::Release);
                }
            }

            for (id, done) in flushes {
                let outcome = if let Some(mut entry) = open.remove(&id) {
                    let flushed_ok = entry.file.flush().is_ok();
                    let capped = entry.capped;
                    let written = entry.written;
                    let path = entry.path;
                    let status = entry.status;
                    drop(entry.file);
                    if flushed_ok {
                        self.open_count.store(open.len(), Ordering::Release);
                        status.written.store(written, Ordering::Release);
                        status.state.store(
                            if capped {
                                SPILL_CAPPED
                            } else {
                                SPILL_CONFIRMED
                            },
                            Ordering::Release,
                        );
                        FlushOutcome::Ok { capped, written }
                    } else {
                        let _ = std::fs::remove_file(path);
                        self.open_count.store(open.len(), Ordering::Release);
                        status.mark_failed(SPILL_FAIL_FLUSH_FAILED);
                        FlushOutcome::Failed
                    }
                } else {
                    FlushOutcome::Failed
                };
                let _ = done.send(outcome);
            }

            if let Some(op) = next_write {
                match op {
                    SpillDataOp::Create {
                        id,
                        path,
                        registry,
                        data,
                        status,
                    } => {
                        let mut opts = OpenOptions::new();
                        opts.write(true).create_new(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            opts.mode(0o600);
                        }
                        let Ok(mut file) = opts.open(&path) else {
                            status.mark_failed(SPILL_FAIL_IO);
                            continue;
                        };
                        if !registry.register(path.clone()) {
                            drop(file);
                            let _ = std::fs::remove_file(&path);
                            status.mark_failed(SPILL_FAIL_REGISTRY_CLOSED);
                            continue;
                        }
                        let (slice_len, capped) = if data.len() > self.max_bytes {
                            (utf8_safe_prefix_len(&data, self.max_bytes), true)
                        } else {
                            (data.len(), false)
                        };
                        if slice_len > 0 && file.write_all(&data[..slice_len]).is_err() {
                            drop(file);
                            let _ = std::fs::remove_file(&path);
                            status.mark_failed(SPILL_FAIL_IO);
                            continue;
                        }
                        open.insert(
                            id,
                            OpenSpill {
                                path,
                                file,
                                written: slice_len,
                                capped,
                                status: status.clone(),
                            },
                        );
                        self.open_count.store(open.len(), Ordering::Release);
                        status.written.store(slice_len, Ordering::Release);
                        status.state.store(
                            if capped {
                                SPILL_CAPPED
                            } else {
                                SPILL_CONFIRMED
                            },
                            Ordering::Release,
                        );
                    }
                    SpillDataOp::Write { id, data } => {
                        if data.is_empty() {
                            continue;
                        }
                        let Some(entry) = open.get_mut(&id) else {
                            continue;
                        };
                        // Once capped, skip ALL subsequent chunks (including already queued ones)
                        // so the spilled file remains a strictly contiguous UTF-8 prefix.
                        if entry.capped {
                            continue;
                        }
                        let remaining = self.max_bytes.saturating_sub(entry.written);
                        let (slice_len, hit_cap) = if data.len() > remaining {
                            (utf8_safe_prefix_len(&data, remaining), true)
                        } else {
                            (data.len(), false)
                        };
                        if slice_len > 0 && entry.file.write_all(&data[..slice_len]).is_err() {
                            let entry = open.remove(&id).expect("entry present");
                            self.open_count.store(open.len(), Ordering::Release);
                            entry.status.mark_failed(SPILL_FAIL_IO);
                            drop(entry.file);
                            let _ = std::fs::remove_file(entry.path);
                            continue;
                        }
                        entry.written += slice_len;
                        entry.status.written.store(entry.written, Ordering::Release);
                        if hit_cap {
                            entry.capped = true;
                            entry.status.state.store(SPILL_CAPPED, Ordering::Release);
                        }
                    }
                }
            }
        }
    }
}

/// UTF-8-safe prefix slice length <= `limit`, avoiding cutting inside a multibyte scalar.
fn utf8_safe_prefix_len(bytes: &[u8], limit: usize) -> usize {
    if bytes.len() <= limit {
        return bytes.len();
    }
    let mut end = limit;
    // Walk back past any UTF-8 continuation bytes (10xxxxxx), then check if the
    // lead byte starts an incomplete sequence crossing `limit`.
    let back = end.min(4);
    for i in (end - back..end).rev() {
        if bytes[i] & 0xc0 != 0x80 {
            if std::str::from_utf8(&bytes[i..end]).is_err_and(|e| e.error_len().is_none()) {
                end = i;
            }
            break;
        }
    }
    end
}

pub(super) fn global_spill_writer() -> Option<Arc<SpillWriter>> {
    static WRITER: Mutex<Option<Arc<SpillWriter>>> = Mutex::new(None);
    let mut guard = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(writer) = &*guard {
        return Some(writer.clone());
    }
    #[cfg(test)]
    let writer = SpillWriter::spawn(SPILL_QUEUE_CAPACITY, MAX_SPILL_BYTES, None)?;
    #[cfg(not(test))]
    let writer = SpillWriter::spawn(SPILL_QUEUE_CAPACITY, MAX_SPILL_BYTES)?;
    *guard = Some(writer.clone());
    Some(writer)
}

#[derive(Default)]
pub(super) enum SpillState {
    #[default]
    Inactive,
    Active {
        id: u64,
        path: PathBuf,
        writer: Arc<SpillWriter>,
        status: Arc<SpillStatus>,
    },
    Flushing {
        id: u64,
        path: PathBuf,
        writer: Arc<SpillWriter>,
        status: Arc<SpillStatus>,
    },
    Flushed {
        path: PathBuf,
        capped: bool,
        written: usize,
    },
    Failed(&'static str),
}

impl Drop for Buffer {
    fn drop(&mut self) {
        match &self.spill {
            SpillState::Active { id, writer, .. } | SpillState::Flushing { id, writer, .. } => {
                writer.abort(*id);
            }
            SpillState::Inactive | SpillState::Flushed { .. } | SpillState::Failed(_) => {}
        }
    }
}

#[derive(Default)]
pub(super) struct Buffer {
    pub(super) bytes: VecDeque<u8>,
    pub(super) end: u64,
    pub(super) cursor: u64,
    pub(super) eof_tail: Vec<u8>,
    pub(super) truncated: bool,
    pub(super) spill_enabled: bool,
    /// Optional workspace-contained spill directory `(dir, workspace_root)`.
    /// When set, spill logs are written inside `<workspace>/.octos/spill/` and
    /// displayed as workspace-relative paths instead of host `/tmp`.
    pub(super) spill_dir: Option<(PathBuf, PathBuf)>,
    pub(super) spill_writer: Option<Arc<SpillWriter>>,
    pub(super) spill_registry: Option<Arc<SpillRegistry>>,
    pub(super) spill: SpillState,
}

/// Safely ensure `<workspace>/.octos/spill` exists without following symlinks.
pub(super) fn workspace_spill_dir(workspace_root: &std::path::Path) -> Option<PathBuf> {
    let canon_root = workspace_root.canonicalize().ok()?;
    let dot_octos = canon_root.join(".octos");
    if let Ok(meta) = std::fs::symlink_metadata(&dot_octos) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    } else if std::fs::create_dir(&dot_octos).is_err() {
        return None;
    }
    let spill_dir = dot_octos.join("spill");
    if let Ok(meta) = std::fs::symlink_metadata(&spill_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    } else if std::fs::create_dir(&spill_dir).is_err() {
        return None;
    }
    let canon_spill = spill_dir.canonicalize().ok()?;
    canon_spill.starts_with(&canon_root).then_some(canon_spill)
}

impl Buffer {
    #[cfg(test)]
    pub(super) fn new(
        spill_enabled: bool,
        spill_writer: Option<Arc<SpillWriter>>,
        spill_registry: Arc<SpillRegistry>,
    ) -> Self {
        Self::with_spill_dir(spill_enabled, None, spill_writer, spill_registry)
    }

    pub(super) fn with_spill_dir(
        spill_enabled: bool,
        spill_dir: Option<(PathBuf, PathBuf)>,
        spill_writer: Option<Arc<SpillWriter>>,
        spill_registry: Arc<SpillRegistry>,
    ) -> Self {
        Self {
            bytes: VecDeque::new(),
            end: 0,
            cursor: 0,
            eof_tail: Vec::new(),
            truncated: false,
            spill_enabled,
            spill_dir,
            spill_writer,
            spill_registry: Some(spill_registry),
            spill: SpillState::Inactive,
        }
    }

    fn display_spill_path(&self, path: &std::path::Path) -> String {
        if let Some((_, ref ws_root)) = self.spill_dir
            && let Ok(rel) = path.strip_prefix(ws_root)
        {
            return rel.display().to_string();
        }
        path.display().to_string()
    }

    pub(super) fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.spill_enabled {
            match &self.spill {
                SpillState::Inactive
                    if self.bytes.len().saturating_add(bytes.len()) > OUTPUT_BYTES =>
                {
                    if let (Some(writer), Some(registry)) =
                        (self.spill_writer.clone(), self.spill_registry.clone())
                    {
                        let id = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
                        let base_dir = self
                            .spill_dir
                            .as_ref()
                            .map(|(dir, _)| dir.clone())
                            .unwrap_or_else(std::env::temp_dir);
                        let path =
                            base_dir.join(format!("octos-cmd-{}-{id}.log", std::process::id()));
                        let status = Arc::new(SpillStatus::new());
                        let mut initial = Vec::with_capacity(self.bytes.len() + bytes.len());
                        let (a, b) = self.bytes.as_slices();
                        initial.extend_from_slice(a);
                        initial.extend_from_slice(b);
                        initial.extend_from_slice(bytes);
                        if writer.enqueue_create(
                            id,
                            path.clone(),
                            registry,
                            initial,
                            status.clone(),
                        ) {
                            self.spill = SpillState::Active {
                                id,
                                path,
                                writer,
                                status,
                            };
                        } else {
                            self.spill = SpillState::Failed("queue_full");
                        }
                    } else {
                        self.spill = SpillState::Failed("writer_unavailable");
                    }
                }
                SpillState::Active {
                    id, writer, status, ..
                } => match status.state.load(Ordering::Acquire) {
                    SPILL_FAILED => {
                        let id = *id;
                        let reason = status.fail_reason_label();
                        let writer = writer.clone();
                        self.spill = SpillState::Failed(reason);
                        writer.abort(id);
                    }
                    // Once capped, stop enqueuing immediately so queue pressure cannot turn a
                    // valid capped prefix into Failed.
                    SPILL_CAPPED => {}
                    _ => {
                        if !writer.enqueue_write(*id, bytes.to_vec()) {
                            status.mark_failed(SPILL_FAIL_QUEUE_FULL);
                            self.spill = SpillState::Failed(status.fail_reason_label());
                        }
                    }
                },
                SpillState::Inactive
                | SpillState::Flushing { .. }
                | SpillState::Flushed { .. }
                | SpillState::Failed(_) => {}
            }
        }
        self.end += bytes.len() as u64;
        self.bytes.extend(bytes);
        let limit = if self.spill_enabled {
            OUTPUT_BYTES
        } else {
            NO_SPILL_OUTPUT_BYTES
        };
        let discard = self.bytes.len().saturating_sub(limit);
        if discard > 0 {
            self.truncated = true;
            self.bytes.drain(..discard);
            while self.bytes.front().is_some_and(|b| b & 0xc0 == 0x80) {
                self.bytes.pop_front();
            }
        }
    }

    pub(super) fn finish(&mut self) -> Option<oneshot::Receiver<FlushOutcome>> {
        let tail = std::mem::take(&mut self.eof_tail);
        self.append(&tail);
        let prev = std::mem::replace(&mut self.spill, SpillState::Inactive);
        match prev {
            SpillState::Active {
                id,
                path,
                writer,
                status,
            } => {
                if status.state.load(Ordering::Acquire) == SPILL_FAILED {
                    let reason = status.fail_reason_label();
                    writer.abort(id);
                    self.spill = SpillState::Failed(reason);
                    None
                } else {
                    let rx = writer.enqueue_flush(id);
                    self.spill = SpillState::Flushing {
                        id,
                        path,
                        writer,
                        status,
                    };
                    Some(rx)
                }
            }
            other => {
                self.spill = other;
                None
            }
        }
    }

    pub(super) fn mark_spill_flushed(&mut self, capped: bool, written: usize) {
        let prev = std::mem::replace(&mut self.spill, SpillState::Inactive);
        match prev {
            SpillState::Flushing { path, .. } | SpillState::Active { path, .. } => {
                self.spill = SpillState::Flushed {
                    path,
                    capped,
                    written,
                };
            }
            other => self.spill = other,
        }
    }

    pub(super) fn mark_spill_failed_and_abort(&mut self, reason_code: u8) {
        let prev = std::mem::replace(&mut self.spill, SpillState::Inactive);
        let label = match prev {
            SpillState::Flushing {
                id, writer, status, ..
            }
            | SpillState::Active {
                id, writer, status, ..
            } => {
                status.mark_failed(reason_code);
                let label = status.fail_reason_label();
                writer.abort(id);
                label
            }
            _ => spill_fail_reason_label(reason_code),
        };
        self.spill = SpillState::Failed(label);
    }

    // Overlapping polls take their cursor before waiting. Keep the bounded tail
    // intact so a faster poll cannot consume a slower poll's view of the stream.
    // On terminal polls of a truncated spill-enabled job, always report the final
    // spill status even if an earlier poll already advanced `cursor` past `oldest`.
    pub(super) fn snapshot(&mut self, start: u64, terminal: bool) -> String {
        let oldest = self.end - self.bytes.len() as u64;
        let skip = start.saturating_sub(oldest) as usize;
        let report_header = start < oldest || (terminal && self.truncated && self.spill_enabled);
        let prefix = if report_header {
            match &self.spill {
                SpillState::Flushed {
                    path,
                    capped: false,
                    ..
                } => format!(
                    "[output truncated (showing tail of {} bytes); full output saved to {} — inspect with read_file/search]\n",
                    self.end,
                    self.display_spill_path(path)
                ),
                SpillState::Flushed {
                    path,
                    capped: true,
                    written,
                } => format!(
                    "[output truncated (showing tail of {} bytes); first {written} bytes saved to {} — inspect with read_file/search]\n",
                    self.end,
                    self.display_spill_path(path)
                ),
                SpillState::Active { path, status, .. }
                | SpillState::Flushing { path, status, .. } => {
                    let st = status.state.load(Ordering::Acquire);
                    let written = status.written.load(Ordering::Acquire);
                    let shown = self.display_spill_path(path);
                    match st {
                        SPILL_PENDING => format!(
                            "[output truncated (showing tail of {} bytes); spill log pending at {shown}]\n",
                            self.end,
                        ),
                        SPILL_CONFIRMED => format!(
                            "[output truncated (showing tail of {} bytes); streaming output to {shown} ({written} bytes confirmed so far) — wait for exit or inspect with read_file/search]\n",
                            self.end,
                        ),
                        SPILL_CAPPED => format!(
                            "[output truncated (showing tail of {} bytes); first {written} bytes saved to {shown} (spill cap reached) — inspect with read_file/search]\n",
                            self.end,
                        ),
                        _ => format!(
                            "[output truncated; spill log unavailable ({})]\n",
                            status.fail_reason_label()
                        ),
                    }
                }
                SpillState::Failed(reason) => {
                    format!("[output truncated; spill log unavailable ({reason})]\n")
                }
                SpillState::Inactive => {
                    if start < oldest {
                        "[output truncated]\n".into()
                    } else {
                        String::new()
                    }
                }
            }
        } else {
            String::new()
        };
        let text = String::from_utf8_lossy(&self.bytes.make_contiguous()[skip..]);
        format!("{prefix}{text}")
    }
}

use std::{
    collections::{HashMap, VecDeque},
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use eyre::{Result, bail, eyre};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::{oneshot, watch},
};
use tokio_util::sync::CancellationToken;

const OUTPUT_BYTES: usize = 24_000;
// Without a spill file this buffer is the only copy available to the caller.
const NO_SPILL_OUTPUT_BYTES: usize = 48_000;
const MAX_SPILL_BYTES: usize = 8 * 1024 * 1024;
const SPILL_QUEUE_CAPACITY: usize = 64;
const TERMINAL_REPLAY: Duration = Duration::from_secs(2);
const MAX_JOBS: usize = 64;
const MAX_LIVE_JOBS: usize = 16;
const COMPLETED_JOB_TTL: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_WAIT: Duration = Duration::from_secs(120);
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(600);
pub(crate) const DEFAULT_DEADLINE: Duration = Duration::from_secs(1800);
pub(crate) const MAX_DEADLINE: Duration = Duration::from_secs(3600);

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
struct SpillRegistry {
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

    fn close_and_clean(&self) {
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

pub(crate) struct Commands {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    spill_registry: Arc<SpillRegistry>,
}

impl Default for Commands {
    fn default() -> Self {
        // Start the shared workers before a child can consume the PID budget.
        // A failed start is retried (and reported) on the next filesystem tool.
        let _ = crate::fs_pool::global();
        Self {
            next_id: AtomicU64::new(0),
            jobs: Mutex::default(),
            spill_registry: Arc::new(SpillRegistry::default()),
        }
    }
}

#[derive(Clone)]
struct FinishedJob {
    status: String,
    finished_at: Instant,
}

struct Job {
    child_id: Option<u32>,
    /// True only when explicitly started with `background=true`; auto-yielded
    /// foreground commands stay `false` so turn completion and cancellation reap them.
    explicit_background: bool,
    collected: OnceLock<Instant>,
    reaped: Arc<AtomicBool>,
    done: watch::Receiver<Option<FinishedJob>>,
    output: Arc<Mutex<Buffer>>,
    cancel: CancellationToken,
}

const SPILL_PENDING: u8 = 0;
const SPILL_CONFIRMED: u8 = 1;
const SPILL_CAPPED: u8 = 2;
const SPILL_FAILED: u8 = 3;

const SPILL_FAIL_NONE: u8 = 0;
const SPILL_FAIL_IO: u8 = 1;
const SPILL_FAIL_QUEUE_FULL: u8 = 2;
const SPILL_FAIL_FLUSH_TIMEOUT: u8 = 3;
const SPILL_FAIL_FLUSH_FAILED: u8 = 4;
const SPILL_FAIL_REGISTRY_CLOSED: u8 = 5;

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
enum FlushOutcome {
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

struct SpillStatus {
    state: AtomicU8,
    written: AtomicUsize,
    fail_reason: AtomicU8,
}

impl SpillStatus {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(SPILL_PENDING),
            written: AtomicUsize::new(0),
            fail_reason: AtomicU8::new(SPILL_FAIL_NONE),
        }
    }

    fn mark_failed(&self, reason: u8) {
        let _ = self.fail_reason.compare_exchange(
            SPILL_FAIL_NONE,
            reason,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.state.store(SPILL_FAILED, Ordering::Release);
    }

    fn fail_reason_label(&self) -> &'static str {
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
struct SpillWriter {
    capacity: usize,
    max_bytes: usize,
    queue: Mutex<SpillQueue>,
    notify: Condvar,
    open_count: AtomicUsize,
}

impl SpillWriter {
    fn spawn(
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

    fn enqueue_create(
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

    fn enqueue_write(&self, id: u64, data: Vec<u8>) -> bool {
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

    fn enqueue_flush(&self, id: u64) -> oneshot::Receiver<FlushOutcome> {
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

    fn abort(&self, id: u64) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.writes.retain(|op| op.id() != id);
        if let Some(SpillControlOp::Flush(tx)) = q.controls.insert(id, SpillControlOp::Abort) {
            let _ = tx.send(FlushOutcome::Failed);
        }
        self.notify.notify_one();
    }

    #[cfg(test)]
    fn shutdown(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.shutdown = true;
        self.notify.notify_all();
    }

    #[cfg(test)]
    fn open_files(&self) -> usize {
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

fn global_spill_writer() -> Option<Arc<SpillWriter>> {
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
enum SpillState {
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
struct Buffer {
    bytes: VecDeque<u8>,
    end: u64,
    cursor: u64,
    eof_tail: Vec<u8>,
    truncated: bool,
    spill_enabled: bool,
    spill_writer: Option<Arc<SpillWriter>>,
    spill_registry: Option<Arc<SpillRegistry>>,
    spill: SpillState,
}

impl Buffer {
    fn new(
        spill_enabled: bool,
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
            spill_writer,
            spill_registry: Some(spill_registry),
            spill: SpillState::Inactive,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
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
                        let path = std::env::temp_dir()
                            .join(format!("octos-cmd-{}-{id}.log", std::process::id()));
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

    fn finish(&mut self) -> Option<oneshot::Receiver<FlushOutcome>> {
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

    fn mark_spill_flushed(&mut self, capped: bool, written: usize) {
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

    fn mark_spill_failed_and_abort(&mut self, reason_code: u8) {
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
    fn snapshot(&mut self, start: u64, terminal: bool) -> String {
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
                    path.display()
                ),
                SpillState::Flushed {
                    path,
                    capped: true,
                    written,
                } => format!(
                    "[output truncated (showing tail of {} bytes); first {written} bytes saved to {} — inspect with read_file/search]\n",
                    self.end,
                    path.display()
                ),
                SpillState::Active { path, status, .. }
                | SpillState::Flushing { path, status, .. } => {
                    let st = status.state.load(Ordering::Acquire);
                    let written = status.written.load(Ordering::Acquire);
                    match st {
                        SPILL_PENDING => format!(
                            "[output truncated (showing tail of {} bytes); spill log pending at {}]\n",
                            self.end,
                            path.display()
                        ),
                        SPILL_CONFIRMED => format!(
                            "[output truncated (showing tail of {} bytes); streaming output to {} ({written} bytes confirmed so far) — wait for exit or inspect with read_file/search]\n",
                            self.end,
                            path.display()
                        ),
                        SPILL_CAPPED => format!(
                            "[output truncated (showing tail of {} bytes); first {written} bytes saved to {} (spill cap reached) — inspect with read_file/search]\n",
                            self.end,
                            path.display()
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

impl Commands {
    pub(crate) fn stop_all(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, job)| job).collect()
        };
        for job in jobs {
            if should_stop_group(&job) {
                stop_group(job.child_id);
            }
            job.cancel.cancel();
        }
    }

    pub(crate) async fn stop_all_and_wait(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, job)| job).collect()
        };
        wait_jobs_stopped(jobs).await;
    }

    pub(crate) async fn stop_foreground_and_wait(&self) {
        let jobs: Vec<_> = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let fg_ids: Vec<u64> = map
                .iter()
                .filter(|(_, job)| !job.explicit_background)
                .map(|(&id, _)| id)
                .collect();
            fg_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        wait_jobs_stopped(jobs).await;
    }

    fn reap_completed(
        jobs: &mut HashMap<u64, Arc<Job>>,
        now: Instant,
        ttl: Duration,
        max_jobs: usize,
        protect_id: Option<u64>,
    ) {
        // Proactively reclaim unpolled completed jobs past TTL on every operation.
        jobs.retain(|&id, job| {
            if let Some(&at) = job.collected.get() {
                return now.saturating_duration_since(at) < TERMINAL_REPLAY;
            }
            if Some(id) == protect_id {
                return true;
            }
            match job.done.borrow().as_ref() {
                Some(done) => now.saturating_duration_since(done.finished_at) < ttl,
                None => true,
            }
        });

        // If still at capacity, evict the oldest completed jobs first rather than wiping all.
        if jobs.len() >= max_jobs {
            let mut completed: Vec<_> = jobs
                .iter()
                .filter(|&(&id, _)| Some(id) != protect_id)
                .filter_map(|(&id, job)| {
                    let done_at = job.done.borrow().as_ref()?.finished_at;
                    let collected = job.collected.get();
                    Some((id, (collected.is_none(), done_at)))
                })
                .collect();
            completed.sort_by_key(|&(_, priority)| priority);
            let to_remove = jobs.len().saturating_sub(max_jobs.saturating_sub(1));
            for (id, _) in completed.into_iter().take(to_remove) {
                jobs.remove(&id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn exec(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        self.exec_with_policy(
            script, root, cwd, sandbox, false, wait, deadline, background,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn exec_with_policy(
        &self,
        script: &str,
        root: &Path,
        cwd: &Path,
        sandbox: bool,
        unrestricted_host: bool,
        wait: Duration,
        deadline: Duration,
        background: bool,
    ) -> Result<(String, bool)> {
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(&mut jobs, Instant::now(), COMPLETED_JOB_TTL, MAX_JOBS, None);
            let live_count = jobs
                .values()
                .filter(|job| job.done.borrow().is_none())
                .count();
            if live_count >= MAX_LIVE_JOBS {
                bail!(
                    "too many running background commands ({live_count}/{MAX_LIVE_JOBS}); poll or cancel an existing job_id first"
                );
            }
            if jobs.len() >= MAX_JOBS {
                bail!("too many background commands");
            }
        }
        let deadline = deadline.clamp(Duration::from_millis(1), MAX_DEADLINE);
        let (mut command, scratch_guard) = crate::sandbox::build_command_with_policy(
            script,
            root,
            cwd,
            sandbox,
            unrestricted_host,
        )?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let spill_enabled = !sandbox && unrestricted_host;
        // Pre-warm the background spill writer before spawning the child process so thread
        // creation never happens lazily under `output.lock()` or after child PID exhaustion.
        let spill_writer = if spill_enabled {
            global_spill_writer()
        } else {
            None
        };
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| eyre!("missing stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| eyre!("missing stderr pipe"))?;
        let child_id = child.id();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (report, done) = watch::channel(None);
        let output = Arc::new(Mutex::new(Buffer::new(
            spill_enabled,
            spill_writer,
            self.spill_registry.clone(),
        )));
        let cancel = CancellationToken::new();
        let reaped = Arc::new(AtomicBool::new(false));
        let job = Arc::new(Job {
            child_id,
            explicit_background: background,
            collected: OnceLock::new(),
            reaped: reaped.clone(),
            done,
            output: output.clone(),
            cancel: cancel.clone(),
        });
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, job);
        tokio::spawn(async move {
            let _scratch_guard = scratch_guard;
            let mut out = tokio::spawn(capture(stdout, output.clone()));
            let mut err = tokio::spawn(capture(stderr, output.clone()));
            let (status, reaped_now) = tokio::select! {
                result = child.wait() => {
                    reaped.store(true, Ordering::Release);
                    (
                        result
                            .map(|s| s.code().map_or_else(|| s.to_string(), |code| code.to_string()))
                            .unwrap_or_else(|error| error.to_string()),
                        true,
                    )
                }
                _ = cancel.cancelled() => ("cancelled".into(), false),
                _ = tokio::time::sleep(deadline) => {
                    let mut status = format!("time limit exceeded (timeout_ms={})", deadline.as_millis());
                    if deadline < Duration::from_secs(5) {
                        status.push_str(". timeout_ms is in milliseconds (60000 for 60 seconds).");
                    }
                    (status, false)
                },
            };
            if !reaped_now {
                stop_group(child_id);
                let _ = child.start_kill();
                let _ = child.wait().await;
                reaped.store(true, Ordering::Release);
            }
            if tokio::time::timeout(Duration::from_secs(2), async {
                let _ = (&mut out).await;
                let _ = (&mut err).await;
            })
            .await
            .is_err()
            {
                out.abort();
                err.abort();
            }
            // Publish incomplete EOF tails, flush any spill file off-lock, and publish terminal status.
            let flush_rx = {
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                buffer.finish()
            };
            if let Some(rx) = flush_rx {
                let outcome = tokio::time::timeout(Duration::from_secs(2), rx).await;
                let mut buffer = output.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok(Ok(FlushOutcome::Ok { capped, written })) => {
                        buffer.mark_spill_flushed(capped, written);
                    }
                    Err(_) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_TIMEOUT);
                    }
                    Ok(Ok(FlushOutcome::Failed)) | Ok(Err(_)) => {
                        buffer.mark_spill_failed_and_abort(SPILL_FAIL_FLUSH_FAILED);
                    }
                }
            }
            report.send_replace(Some(FinishedJob {
                status,
                finished_at: Instant::now(),
            }));
        });
        self.observe(id, if background { Duration::ZERO } else { wait }, true)
            .await
    }

    pub(crate) async fn stop_job(&self, id: u64) -> Result<(String, bool)> {
        let job = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(
                &mut jobs,
                Instant::now(),
                COMPLETED_JOB_TTL,
                MAX_JOBS,
                Some(id),
            );
            jobs.remove(&id)
                .ok_or_else(|| eyre!("unknown or collected job {id}"))?
        };
        let already_done = job.done.borrow().as_ref().map(|d| d.status.clone());
        let was_already_done = already_done.is_some();
        let status = match already_done {
            Some(status) => status,
            None => {
                if should_stop_group(&job) {
                    stop_group(job.child_id);
                }
                job.cancel.cancel();
                let mut done = job.done.clone();
                if done.borrow().is_none() {
                    let _ = tokio::time::timeout(Duration::from_secs(2), done.changed()).await;
                }
                done.borrow()
                    .as_ref()
                    .map(|d| d.status.clone())
                    .unwrap_or_else(|| "cancelled".into())
            }
        };
        let mut buffer = job.output.lock().unwrap_or_else(|e| e.into_inner());
        let start = buffer.cursor;
        let text = buffer.snapshot(start, true);
        if was_already_done {
            Ok((
                format!("Job {id} already finished (Exit: {status}).\n{text}"),
                status != "0",
            ))
        } else {
            Ok((
                format!("Stopped job {id} (status: {status}).\n{text}"),
                false,
            ))
        }
    }

    pub(crate) async fn poll(&self, id: u64, wait: Duration) -> Result<(String, bool)> {
        self.observe(id, wait, false).await
    }

    async fn observe(&self, id: u64, wait: Duration, initial: bool) -> Result<(String, bool)> {
        let (job, start) = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            Self::reap_completed(
                &mut jobs,
                Instant::now(),
                COMPLETED_JOB_TTL,
                MAX_JOBS,
                Some(id),
            );
            let job = jobs
                .get(&id)
                .cloned()
                .ok_or_else(|| eyre!("unknown or collected job {id}"))?;
            let start = job.output.lock().unwrap_or_else(|e| e.into_inner()).cursor;
            (job, start)
        };
        let mut done = job.done.clone();
        if done.borrow().is_none() {
            if !wait.is_zero() {
                let _ = tokio::time::timeout(wait, done.changed()).await;
            } else if !initial {
                // Admit sibling zero-wait polls from the same parallel tool batch.
                tokio::task::yield_now().await;
            }
        }
        let (status, text) = {
            let mut buffer = job.output.lock().unwrap_or_else(|e| e.into_inner());
            let status = done.borrow().as_ref().map(|d| d.status.clone());
            if status.is_some() {
                // Leave the final cursor available briefly for late siblings.
                job.collected.get_or_init(Instant::now);
            } else {
                buffer.cursor = buffer.end;
            }
            let text = buffer.snapshot(start, status.is_some());
            (status, text)
        };
        match status {
            Some(status) => {
                if initial {
                    self.jobs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                }
                Ok((format!("Exit: {status}\n{text}"), status != "0"))
            }
            None => {
                let scope_note = if job.explicit_background {
                    format!(
                        "Running in background. job_id={id}. Poll exec_command with job_id={id} or stop with job_id={id}, cancel=true."
                    )
                } else {
                    format!(
                        "Command still running (turn-scoped; stops when this turn ends). job_id={id}. Poll exec_command with job_id={id} or stop with job_id={id}, cancel=true."
                    )
                };
                Ok((format!("{scope_note}\n{text}"), false))
            }
        }
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.stop_all();
        self.spill_registry.close_and_clean();
    }
}

fn should_stop_group(job: &Job) -> bool {
    job.done.borrow().is_none() && !job.reaped.load(Ordering::Acquire)
}

async fn wait_jobs_stopped(jobs: Vec<Arc<Job>>) {
    for job in &jobs {
        if should_stop_group(job) {
            stop_group(job.child_id);
        }
        job.cancel.cancel();
    }
    for job in jobs {
        let mut done = job.done.clone();
        if done.borrow().is_none() {
            let _ = tokio::time::timeout(Duration::from_secs(2), done.changed()).await;
        }
    }
}

fn stop_group(id: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = id.and_then(|id| rustix::process::Pid::from_raw(id as i32)) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(pid) = id {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

async fn capture(mut reader: impl AsyncRead + Unpin, output: Arc<Mutex<Buffer>>) {
    // Each pipe owns its incomplete scalar. Bytes from the other pipe must
    // never land between a UTF-8 lead byte and its continuation bytes.
    let mut chunk = [0; 4096];
    let mut pending = 0;
    while let Ok(n) = reader.read(&mut chunk[pending..]).await {
        if n == 0 {
            break;
        }
        let len = pending + n;
        let ready = (0..len)
            .rev()
            .take(3)
            .find(|&i| chunk[i] & 0xc0 != 0x80)
            .filter(|&i| {
                std::str::from_utf8(&chunk[i..len]).is_err_and(|e| e.error_len().is_none())
            })
            .unwrap_or(len);
        output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(&chunk[..ready]);
        chunk.copy_within(ready..len, 0);
        pending = len - ready;
    }
    output
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .eof_tail
        .extend_from_slice(&chunk[..pending]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlapping_polls_share_output_and_replay_only_the_last_chunk() {
        let commands = Commands::default();
        let (tx, done) = watch::channel(None);
        let output = Arc::new(Mutex::new(Buffer::default()));
        commands.jobs.lock().unwrap().insert(
            1,
            Arc::new(Job {
                child_id: None,
                explicit_background: true,
                collected: OnceLock::new(),
                reaped: Arc::new(AtomicBool::new(true)),
                done,
                output: output.clone(),
                cancel: CancellationToken::new(),
            }),
        );
        output.lock().unwrap().append(b"first");
        let (a, b) = tokio::join!(
            commands.poll(1, Duration::ZERO),
            commands.poll(1, Duration::ZERO)
        );
        let a = a.unwrap();
        assert_eq!(a, b.unwrap());
        assert!(a.0.ends_with("first"));
        assert!(
            !commands
                .poll(1, Duration::ZERO)
                .await
                .unwrap()
                .0
                .contains("first")
        );

        let mut a = Box::pin(commands.poll(1, DEFAULT_WAIT));
        let mut b = Box::pin(commands.poll(1, DEFAULT_WAIT));
        assert!(futures::poll!(&mut a).is_pending());
        assert!(futures::poll!(&mut b).is_pending());
        output.lock().unwrap().append(b"last");
        tx.send_replace(Some(FinishedJob {
            status: "7".into(),
            finished_at: Instant::now(),
        }));
        let expected = ("Exit: 7\nlast".to_owned(), true);
        assert_eq!(a.await.unwrap(), expected);
        assert_eq!(b.await.unwrap(), expected);
        assert_eq!(commands.poll(1, Duration::ZERO).await.unwrap(), expected);
        let mut jobs = commands.jobs.lock().unwrap();
        Commands::reap_completed(
            &mut jobs,
            Instant::now() + TERMINAL_REPLAY,
            COMPLETED_JOB_TTL,
            MAX_JOBS,
            Some(1),
        );
        assert!(jobs.is_empty());
    }

    #[tokio::test]
    async fn capture_carries_utf8_per_pipe_and_flushes_incomplete_bytes_at_eof() {
        use tokio::io::AsyncWriteExt;
        let output = Arc::new(Mutex::new(Buffer::default()));
        let (mut tx, rx) = tokio::io::duplex(16);
        let mut out = Box::pin(capture(rx, output.clone()));
        tx.write_all(b"A\xf0\x9f").await.unwrap();
        assert!(futures::poll!(&mut out).is_pending());
        assert_eq!(output.lock().unwrap().snapshot(0, false), "A");
        capture("中".as_bytes(), output.clone()).await;
        tx.write_all(b"\x90\x99\xe2").await.unwrap();
        assert!(futures::poll!(&mut out).is_pending());
        assert_eq!(output.lock().unwrap().snapshot(1, false), "中🐙");
        drop(tx);
        out.await;
        assert_eq!(output.lock().unwrap().snapshot(1, false), "中🐙");
        output.lock().unwrap().finish();
        assert_eq!(output.lock().unwrap().snapshot(1, true), "中🐙\u{fffd}");
    }

    #[test]
    fn restricted_output_preserves_the_only_copy_up_to_48kb() {
        let mut buffer = Buffer::default();
        let payload = "a".repeat(48_000);
        buffer.append(payload.as_bytes());
        assert_eq!(buffer.snapshot(0, false).len(), payload.len());
        assert_eq!(buffer.snapshot(0, false), payload);
        buffer.append(b"z");
        assert!(buffer.snapshot(0, false).starts_with("[output truncated]"));
    }

    #[test]
    fn truncated_tail_starts_at_a_scalar_boundary() {
        let mut buffer = Buffer::default();
        buffer.append("🐙".as_bytes());
        buffer.append(&vec![b'a'; NO_SPILL_OUTPUT_BYTES - 3]);
        assert_eq!(
            buffer.snapshot(0, false),
            format!(
                "[output truncated]\n{}",
                "a".repeat(NO_SPILL_OUTPUT_BYTES - 3)
            )
        );
        assert_eq!(
            buffer.snapshot(4, false),
            "a".repeat(NO_SPILL_OUTPUT_BYTES - 3)
        );
    }

    #[tokio::test]
    async fn sequential_commands_past_64_do_not_evict_unpolled_completed_job() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Spawn 1 background job and wait for it to finish WITHOUT polling it.
        let (started, is_err) = commands
            .exec(
                "echo bg-still-here",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(!is_err);
        assert!(started.contains("job_id=1"), "{started}");

        // Wait until background job #1 has completed while still unpolled in the map.
        let mut bg_done = commands.jobs.lock().unwrap().get(&1).unwrap().done.clone();
        if bg_done.borrow().is_none() {
            tokio::time::timeout(Duration::from_secs(5), bg_done.changed())
                .await
                .unwrap()
                .unwrap();
        }
        assert!(bg_done.borrow().is_some());

        // Run 70 sequential commands (pushing next_id well past 64 while jobs.len() stays <= 2).
        for _ in 0..70 {
            let (out, err) = commands
                .exec(
                    "true",
                    dir.path(),
                    dir.path(),
                    false,
                    Duration::from_secs(5),
                    DEFAULT_DEADLINE,
                    false,
                )
                .await
                .unwrap();
            assert!(!err, "{out}");
        }

        // Unpolled completed job #1 must STILL be present and collectible.
        let (collected, err) = commands.poll(1, Duration::from_secs(5)).await.unwrap();
        assert!(!err, "{collected}");
        assert!(collected.contains("Exit: 0"), "{collected}");
        assert!(collected.contains("bg-still-here"), "{collected}");
    }

    #[test]
    fn should_stop_group_skips_completed_and_reaped_jobs() {
        let (tx, rx) = watch::channel(None);
        let reaped = Arc::new(AtomicBool::new(false));
        let job = Job {
            child_id: Some(999_999),
            explicit_background: true,
            collected: OnceLock::new(),
            reaped: reaped.clone(),
            done: rx,
            output: Arc::new(Mutex::new(Buffer::default())),
            cancel: CancellationToken::new(),
        };
        // Live, unreaped job: eligible to signal.
        assert!(should_stop_group(&job));

        // Reaped (even before done watch is updated): must NOT signal PID.
        reaped.store(true, Ordering::Release);
        assert!(!should_stop_group(&job));

        // Done (even if reaped wasn't flipped): must NOT signal PID.
        reaped.store(false, Ordering::Release);
        tx.send_replace(Some(FinishedJob {
            status: "0".into(),
            finished_at: Instant::now(),
        }));
        assert!(!should_stop_group(&job));
    }

    #[test]
    fn reap_completed_expires_by_ttl_and_evicts_oldest_first_at_capacity() {
        let base = Instant::now();
        let make_job = |finished_at: Option<Instant>| {
            let (_tx, rx) = watch::channel(finished_at.map(|t| FinishedJob {
                status: "0".into(),
                finished_at: t,
            }));
            Arc::new(Job {
                child_id: None,
                explicit_background: true,
                collected: OnceLock::new(),
                reaped: Arc::new(AtomicBool::new(finished_at.is_some())),
                done: rx,
                output: Arc::new(Mutex::new(Buffer::default())),
                cancel: CancellationToken::new(),
            })
        };

        let mut jobs = HashMap::new();
        jobs.insert(1, make_job(Some(base)));
        jobs.insert(2, make_job(Some(base + Duration::from_secs(300))));
        jobs.insert(3, make_job(Some(base + Duration::from_secs(550))));
        jobs.insert(4, make_job(None)); // still running

        // At t = base + 600s with TTL = 600s: job #1 expires proactively even well below capacity.
        Commands::reap_completed(
            &mut jobs,
            base + Duration::from_secs(600),
            Duration::from_secs(600),
            64,
            None,
        );
        assert!(!jobs.contains_key(&1));
        assert!(jobs.contains_key(&2));
        assert!(jobs.contains_key(&3));
        assert!(jobs.contains_key(&4));

        // At capacity (max_jobs = 3, currently 3 jobs): evicts oldest completed (#2), keeps newer (#3) and live (#4).
        Commands::reap_completed(
            &mut jobs,
            base + Duration::from_secs(600),
            Duration::from_secs(600),
            3,
            None,
        );
        assert!(!jobs.contains_key(&2));
        assert!(jobs.contains_key(&3));
        assert!(jobs.contains_key(&4));
    }

    #[tokio::test]
    async fn stop_all_and_wait_stops_live_background_job_and_skips_completed_job() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Start a completed background job and a live background job.
        commands
            .exec(
                "true",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        let mut done1 = commands.jobs.lock().unwrap().get(&1).unwrap().done.clone();
        if done1.borrow().is_none() {
            tokio::time::timeout(Duration::from_secs(5), done1.changed())
                .await
                .unwrap()
                .unwrap();
        }
        assert!(
            !should_stop_group(commands.jobs.lock().unwrap().get(&1).unwrap()),
            "completed job must never be eligible for killpg"
        );

        commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(should_stop_group(
            commands.jobs.lock().unwrap().get(&2).unwrap()
        ));

        commands.stop_all_and_wait().await;
        assert!(commands.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn capacity_evicts_completed_jobs_and_caps_live_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Fill table with 64 completed jobs; admitting a 65th evicts them and succeeds.
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 1..=64 {
                let (_tx, rx) = watch::channel(Some(FinishedJob {
                    status: "0".into(),
                    finished_at: Instant::now(),
                }));
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        explicit_background: true,
                        collected: OnceLock::new(),
                        reaped: Arc::new(AtomicBool::new(true)),
                        done: rx,
                        output: Arc::new(Mutex::new(Buffer::default())),
                        cancel: CancellationToken::new(),
                    }),
                );
            }
        }
        commands.next_id.store(64, Ordering::Relaxed);
        let (out, err) = commands
            .exec(
                "echo ok",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap();
        assert!(!err, "{out}");
        assert!(out.contains("ok"), "{out}");

        // Fill table with MAX_LIVE_JOBS live jobs; admitting another fails with a clear limit error.
        {
            let mut map = commands.jobs.lock().unwrap();
            for id in 100..(100 + MAX_LIVE_JOBS as u64) {
                let (_tx, rx) = watch::channel(None);
                map.insert(
                    id,
                    Arc::new(Job {
                        child_id: None,
                        explicit_background: true,
                        collected: OnceLock::new(),
                        reaped: Arc::new(AtomicBool::new(false)),
                        done: rx,
                        output: Arc::new(Mutex::new(Buffer::default())),
                        cancel: CancellationToken::new(),
                    }),
                );
            }
        }
        let err = commands
            .exec(
                "echo blocked",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(5),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("too many running background commands"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn auto_yielded_job_stays_turn_scoped_while_explicit_background_survives_and_stop_job_kills()
     {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();

        // Foreground command that auto-yields after 50ms must NOT become explicit_background.
        let (fg_out, fg_err) = commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_millis(50),
                DEFAULT_DEADLINE,
                false,
            )
            .await
            .unwrap();
        assert!(!fg_err, "{fg_out}");
        assert!(fg_out.contains("turn-scoped"), "{fg_out}");
        assert!(fg_out.contains("job_id=1"), "{fg_out}");

        // Explicit background job stays alive across `stop_foreground_and_wait`.
        let (bg_out, bg_err) = commands
            .exec(
                "sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_millis(50),
                DEFAULT_DEADLINE,
                true,
            )
            .await
            .unwrap();
        assert!(!bg_err, "{bg_out}");
        assert!(bg_out.contains("job_id=2"), "{bg_out}");

        // Ending the turn reaps job #1 (auto-yielded foreground), leaves job #2 (explicit bg).
        commands.stop_foreground_and_wait().await;
        {
            let map = commands.jobs.lock().unwrap();
            assert!(
                !map.contains_key(&1),
                "auto-yielded job must be reaped at turn end"
            );
            assert!(
                map.contains_key(&2),
                "explicit background job must survive turn end"
            );
        }

        // Explicit `stop_job(2)` terminates and removes job #2.
        let (stopped, stop_err) = commands.stop_job(2).await.unwrap();
        assert!(!stop_err, "{stopped}");
        assert!(stopped.contains("Stopped job 2"), "{stopped}");
        assert!(commands.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deadline_kills_command_and_reports_time_limit_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let commands = Commands::default();
        let (out, err) = commands
            .exec(
                "echo started && sleep 30",
                dir.path(),
                dir.path(),
                false,
                Duration::from_secs(3),
                Duration::from_millis(120),
                false,
            )
            .await
            .unwrap();
        assert!(err, "deadline expiry must return is_error=true: {out}");
        assert!(out.contains("Exit: time limit exceeded"), "{out}");
        assert!(out.contains("timeout_ms=120"), "{out}");
        assert!(out.contains("milliseconds"), "{out}");
        assert!(out.contains("started"), "{out}");
        assert!(commands.jobs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn oversized_output_spills_full_log_only_in_unrestricted_mode_and_cleans_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let script = "printf 'HEAD_SENTINEL_0001\\n'; head -c 70000 /dev/zero | tr '\\0' 'A'; printf '\\nTAIL_SENTINEL_9999\\n'";

        // 1. Server/restricted mode (`unrestricted_host = false`) keeps 48KB tail without spilling to host /tmp.
        let restricted = Commands::default();
        let (out_r, err_r) = restricted
            .exec_with_policy(
                script,
                dir.path(),
                dir.path(),
                false,
                false,
                Duration::from_secs(10),
                Duration::from_secs(30),
                false,
            )
            .await
            .unwrap();
        assert!(!err_r, "{out_r}");
        assert!(out_r.contains("TAIL_SENTINEL_9999"));
        assert!(!out_r.contains("full output saved to"), "{out_r}");

        // 2. CLI unrestricted mode (`unrestricted_host = true`) spills full output to /tmp and cleans up on Drop.
        let spill_path = {
            let unrestricted = Commands::default();
            let (out_u, err_u) = unrestricted
                .exec_with_policy(
                    script,
                    dir.path(),
                    dir.path(),
                    false,
                    true,
                    Duration::from_secs(10),
                    Duration::from_secs(30),
                    false,
                )
                .await
                .unwrap();
            assert!(!err_u, "{out_u}");
            assert!(out_u.contains("TAIL_SENTINEL_9999"));
            let marker = "full output saved to ";
            let after = out_u
                .split(marker)
                .nth(1)
                .expect("expected spill file path in truncated output");
            let path = PathBuf::from(after.split(" — ").next().unwrap().trim());
            let spilled = std::fs::read_to_string(&path).unwrap();
            assert!(spilled.contains("HEAD_SENTINEL_0001"));
            assert!(spilled.contains("TAIL_SENTINEL_9999"));
            assert!(spilled.len() > 70_000);
            path
        };
        assert!(
            !spill_path.exists(),
            "spill log must be cleaned up when Commands drops"
        );
    }

    #[tokio::test]
    async fn spill_capacity_one_overflow_reclaims_fd_and_cap_keeps_contiguous_utf8_prefix() {
        // 1. Capacity-1 queue paused after Create: overflow reliably aborts & releases FD on resume.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let writer = SpillWriter::spawn(1, 64, Some(gate.clone())).unwrap();
        let registry = Arc::new(SpillRegistry::default());
        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("cap1-overflow.log");
        let status1 = Arc::new(SpillStatus::new());

        assert!(writer.enqueue_create(
            1,
            path1.clone(),
            registry.clone(),
            b"hello".to_vec(),
            status1.clone(),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while status1.state.load(Ordering::Acquire) == SPILL_PENDING {
            assert!(Instant::now() < deadline, "Create did not confirm in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status1.state.load(Ordering::Acquire), SPILL_CONFIRMED);
        assert_eq!(writer.open_files(), 1);

        // Pause writer, fill capacity=1 with Write #1, overflow on Write #2 -> must enqueue Abort.
        *gate.0.lock().unwrap() = true;
        assert!(writer.enqueue_write(1, b"chunk1".to_vec()));
        assert!(!writer.enqueue_write(1, b"chunk2".to_vec()));
        assert_eq!(writer.open_files(), 1);

        // Resume writer -> Abort drains first, closes File (open_files==0) and removes temp file.
        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer.open_files() > 0 {
            assert!(
                Instant::now() < deadline,
                "FD was not reclaimed after resume"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status1.state.load(Ordering::Acquire), SPILL_FAILED);
        assert!(!path1.exists(), "aborted spill file must be deleted");
        writer.shutdown();

        // 2. Cap with 1 byte remaining + multibyte "中" + already-queued ASCII "A":
        // must write 0 bytes for "中", set capped, skip "A", stop producer enqueues, and report written=9.
        let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
        let writer2 = SpillWriter::spawn(4, 10, Some(gate2.clone())).unwrap();
        let path2 = dir.path().join("utf8-cap.log");
        let status2 = Arc::new(SpillStatus::new());
        assert!(writer2.enqueue_create(
            2,
            path2.clone(),
            registry.clone(),
            b"123456789".to_vec(), // 9 bytes, 1 byte remaining
            status2.clone(),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while status2.state.load(Ordering::Acquire) == SPILL_PENDING {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Pause so both "中" and "A" are already queued before writer sees the cap.
        *gate2.0.lock().unwrap() = true;
        assert!(writer2.enqueue_write(2, "中".as_bytes().to_vec()));
        assert!(writer2.enqueue_write(2, b"A".to_vec()));
        let flush_rx = writer2.enqueue_flush(2);
        *gate2.0.lock().unwrap() = false;
        gate2.1.notify_all();

        let outcome = tokio::time::timeout(Duration::from_secs(2), flush_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            FlushOutcome::Ok {
                capped: true,
                written: 9
            }
        );
        assert_eq!(writer2.open_files(), 0);
        assert_eq!(std::fs::read_to_string(&path2).unwrap(), "123456789");
        writer2.shutdown();

        // 3. Pending mid-run poll never claims "full output saved", and terminal poll reports
        // final spill status even after an earlier poll advanced cursor to end.
        let gate3 = Arc::new((Mutex::new(true), Condvar::new()));
        let writer3 = SpillWriter::spawn(4, 1024 * 1024, Some(gate3.clone())).unwrap();
        let mut buf = Buffer::new(true, Some(writer3.clone()), registry.clone());
        buf.append(&vec![b'x'; OUTPUT_BYTES + 100]);
        let mid = buf.snapshot(0, false);
        assert!(mid.contains("spill log pending"), "{mid}");
        assert!(!mid.contains("full output saved"), "{mid}");
        // Simulate mid-run poll advancing cursor to end with zero subsequent output.
        buf.cursor = buf.end;
        let rx3 = buf.finish().expect("flush rx");
        *gate3.0.lock().unwrap() = false;
        gate3.1.notify_all();
        let outcome3 = tokio::time::timeout(Duration::from_secs(2), rx3)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome3,
            FlushOutcome::Ok {
                capped: false,
                written: OUTPUT_BYTES + 100
            }
        );
        buf.mark_spill_flushed(false, OUTPUT_BYTES + 100);
        let term = buf.snapshot(buf.cursor, true);
        assert!(
            term.contains("full output saved to "),
            "terminal poll must report spill status even when start==end: {term}"
        );
        // Also verify producer skips enqueues once capped (cannot overflow capacity=1).
        let writer4 = SpillWriter::spawn(1, 10, None).unwrap();
        let mut buf4 = Buffer::new(true, Some(writer4.clone()), registry.clone());
        buf4.append(&vec![b'a'; OUTPUT_BYTES + 10]);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let SpillState::Active { ref status, .. } = buf4.spill
                && status.state.load(Ordering::Acquire) == SPILL_CAPPED
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Flood many chunks after capped: must stay Active (capped), never flip to Failed.
        for _ in 0..16 {
            buf4.append(b"more-after-cap");
        }
        let rx4 = buf4.finish().expect("flush rx4");
        let outcome4 = tokio::time::timeout(Duration::from_secs(2), rx4)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome4,
            FlushOutcome::Ok {
                capped: true,
                written: 10
            }
        );

        // 4. Pre-existing colliding file at spill path must NEVER be deleted by Create failure or Abort.
        let existing_path = dir.path().join("preexisting.log");
        std::fs::write(&existing_path, "keep-me-intact").unwrap();
        let status5 = Arc::new(SpillStatus::new());
        assert!(writer4.enqueue_create(
            99,
            existing_path.clone(),
            registry,
            b"new-data".to_vec(),
            status5.clone(),
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while status5.state.load(Ordering::Acquire) == SPILL_PENDING {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status5.state.load(Ordering::Acquire), SPILL_FAILED);
        assert_eq!(status5.fail_reason_label(), "io_error");
        writer4.abort(99);
        // Synchronize with writer via a dummy flush on another unused id.
        let _ = tokio::time::timeout(Duration::from_secs(2), writer4.enqueue_flush(100)).await;
        assert_eq!(
            std::fs::read_to_string(&existing_path).unwrap(),
            "keep-me-intact",
            "Abort after create_new collision must never delete a pre-existing file"
        );

        // 5. Missing pre-warmed writer reports explicit `(writer_unavailable)` reason code.
        let mut buf5 = Buffer::new(true, None, Arc::new(SpillRegistry::default()));
        buf5.append(&vec![b'z'; OUTPUT_BYTES + 10]);
        let snap5 = buf5.snapshot(0, true);
        assert!(
            snap5.contains("spill log unavailable (writer_unavailable)"),
            "{snap5}"
        );

        writer3.shutdown();
        writer4.shutdown();
    }
}

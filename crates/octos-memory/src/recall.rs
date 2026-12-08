//! The Recall tier: one index over app records (Documents), mirrored
//! episodes and memory-bank pages (Knowledge), with small int8 vectors, a
//! persisted HNSW graph and heat-based aging.
//!
//! Design record: `docs/adr/personal-memory-tiers.md`. Budget for 10k mails
//! + 5k events: ~14 MB on disk, <15 MB resident.
//!
//! Storage: `<data_dir>/recall.redb` (tables `records`, `vectors`, `meta`)
//! plus `<data_dir>/recall-index/` holding the dumped graph and a manifest
//! that pins it to a (embedder, dimension, generation) triple. When the
//! manifest matches, open reloads the graph instead of rebuilding it; when
//! it does not (embedder changed, crash before a dump), the graph is rebuilt
//! from the stored int8 vectors and dumped again.
//!
//! The store is synchronous: every operation is a few milliseconds and the
//! callers (agent tools, UI protocol, FFI) already run on blocking-safe
//! threads or wrap it in `spawn_blocking`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use bincode::Options;
use chrono::{DateTime, Utc};
use eyre::{Context, Result};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::hybrid_search::{Bm25Snapshot, HybridIndex};
use crate::quant::{QuantizedVector, mrl_truncate};
use crate::record::{Record, RecordKind, Trust, heat_from_parts};

mod management;
pub use management::RecordDeleteOutcome;

const RECORDS_TABLE: TableDefinition<&str, &str> = TableDefinition::new("records");
const VECTORS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("vectors");
const META_TABLE: TableDefinition<&str, &str> = TableDefinition::new("meta");
const INDEX_DIR: &str = "recall-index";
const GRAPH_BASENAME: &str = "recall";
const MANIFEST_FILE: &str = "manifest.json";
const SNAPSHOT_FILE: &str = "snapshot.bin";
const SNAPSHOT_MAGIC: [u8; 8] = *b"OCTRCL01";
const SNAPSHOT_VERSION: u32 = 1;
/// Hard ceiling on the serialized snapshot header (normal header is <100 B).
const MAX_SNAPSHOT_HEADER_BYTES: u64 = 64 * 1024;
/// Hard ceiling on the persisted snapshot file size (15k × 2 KB records ≈ 12–15 MiB).
/// Enforced via file metadata before reading, via `Read::take` during reading
/// (defending against TOCTOU growth), and in bincode deserialization so an
/// oversized or sparse `snapshot.bin` falls back cleanly without unbounded allocation.
const MAX_SNAPSHOT_BYTES: u64 = 256 * 1024 * 1024;
/// Upper bound on upfront `Vec::with_capacity` when buffering the snapshot body.
const MAX_SNAPSHOT_PREALLOC_BYTES: u64 = 16 * 1024 * 1024;
/// Tombstones tolerated in the graph before a compaction rebuild.
const COMPACT_MIN_TOMBSTONES: usize = 1_000;

/// Default stored/resident vector width (Matryoshka-truncated).
pub const DEFAULT_RECALL_DIMENSION: usize = 256;

/// Tunables. Defaults follow the ADR budget.
#[derive(Debug, Clone)]
pub struct RecallConfig {
    pub dimension: usize,
    pub embedder_id: String,
    pub hot_days: i64,
    pub half_life_days: f32,
    pub max_resident_vectors: usize,
    pub max_records_per_source: usize,
}

impl Default for RecallConfig {
    fn default() -> Self {
        Self {
            dimension: DEFAULT_RECALL_DIMENSION,
            embedder_id: String::new(),
            hot_days: 180,
            half_life_days: 120.0,
            max_resident_vectors: 10_000,
            max_records_per_source: 20_000,
        }
    }
}

/// Compact per-record facts kept in memory for filtering (~100 B each).
#[derive(Debug, Clone)]
struct Meta {
    kind: RecordKind,
    source: String,
    timestamp: DateTime<Utc>,
    size_bytes: usize,
    stored_vector: bool,
    resident: bool,
    visits: u32,
    last_visit: Option<DateTime<Utc>>,
    promoted: bool,
}

impl Meta {
    fn from_record(r: &Record, stored_vector: bool, resident: bool) -> Self {
        Self {
            kind: r.kind,
            source: r.source.clone(),
            timestamp: r.timestamp,
            size_bytes: r.size_bytes(),
            stored_vector,
            resident,
            visits: r.visits,
            last_visit: r.last_visit,
            promoted: r.promoted,
        }
    }

    fn heat(&self, now: DateTime<Utc>, half_life_days: f32) -> f32 {
        heat_from_parts(
            self.timestamp,
            self.last_visit,
            self.visits,
            self.size_bytes,
            now,
            half_life_days,
        )
    }

    fn to_wire(&self, source_idx: u32) -> MetaWire {
        let kind = match self.kind {
            RecordKind::Episode => 0,
            RecordKind::Document => 1,
            RecordKind::Knowledge => 2,
        };
        MetaWire {
            kind,
            source_idx,
            ts_secs: self.timestamp.timestamp(),
            ts_nsecs: self.timestamp.timestamp_subsec_nanos(),
            size_bytes: self.size_bytes as u64,
            stored_vector: self.stored_vector,
            resident: self.resident,
            visits: self.visits,
            last_visit: self
                .last_visit
                .map(|t| (t.timestamp(), t.timestamp_subsec_nanos())),
            promoted: self.promoted,
        }
    }

    fn from_wire(w: MetaWire, sources: &[String]) -> Result<Self> {
        let kind = match w.kind {
            0 => RecordKind::Episode,
            1 => RecordKind::Document,
            2 => RecordKind::Knowledge,
            other => {
                return Err(eyre::eyre!(
                    "invalid record kind in recall snapshot: {other}"
                ));
            }
        };
        let source = sources
            .get(w.source_idx as usize)
            .ok_or_else(|| eyre::eyre!("invalid source index in recall snapshot"))?
            .clone();
        let timestamp = DateTime::from_timestamp(w.ts_secs, w.ts_nsecs)
            .ok_or_else(|| eyre::eyre!("invalid timestamp in recall snapshot"))?;
        let last_visit = match w.last_visit {
            Some((secs, nsecs)) => Some(
                DateTime::from_timestamp(secs, nsecs)
                    .ok_or_else(|| eyre::eyre!("invalid last_visit in recall snapshot"))?,
            ),
            None => None,
        };
        Ok(Self {
            kind,
            source,
            timestamp,
            size_bytes: usize::try_from(w.size_bytes)
                .map_err(|_| eyre::eyre!("size_bytes overflow in recall snapshot"))?,
            stored_vector: w.stored_vector,
            resident: w.resident,
            visits: w.visits,
            last_visit,
            promoted: w.promoted,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct MetaWire {
    kind: u8,
    source_idx: u32,
    ts_secs: i64,
    ts_nsecs: u32,
    size_bytes: u64,
    stored_vector: bool,
    resident: bool,
    visits: u32,
    last_visit: Option<(i64, u32)>,
    promoted: bool,
}

#[derive(Serialize, Deserialize)]
struct SnapshotHeader {
    magic: [u8; 8],
    version: u32,
    embedder_id: String,
    dimension: usize,
    generation: u64,
    state_rev: u64,
    has_hnsw: bool,
}

#[derive(Serialize, Deserialize)]
struct SnapshotBody {
    sources: Vec<String>,
    meta: Vec<MetaWire>,
    bm25: Bm25Snapshot,
}

struct CountingReader<R> {
    inner: R,
    bytes_read: u64,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        Ok(n)
    }
}

/// Coherent in-memory index, metadata, and generation state under a single lock.
struct RecallState {
    index: HybridIndex,
    meta: HashMap<String, Meta>,
    generation: u64,
    state_rev: u64,
    graph_persisted: bool,
}

impl RecallState {
    fn bump_generation(&mut self) -> u64 {
        self.generation += 1;
        self.graph_persisted = false;
        self.generation
    }

    fn bump_state_rev(&mut self) -> u64 {
        self.state_rev += 1;
        self.state_rev
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    embedder_id: String,
    dimension: usize,
    generation: u64,
    layout: Vec<(String, bool)>,
}

/// Filters for [`RecallStore::search`].
#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub kinds: Vec<RecordKind>,
    pub sources: Vec<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
}

/// One search result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hit {
    pub id: String,
    pub kind: RecordKind,
    pub source: String,
    pub title: String,
    #[serde(rename = "abstract")]
    pub abstract_: String,
    pub score: f32,
    pub timestamp: DateTime<Utc>,
    pub trust: Trust,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpsertReport {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub vectors_stored: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgeReport {
    pub vectors_evicted: usize,
    pub records_deleted: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallStats {
    pub records: usize,
    pub vectors_stored: usize,
    pub vectors_resident: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub by_source: BTreeMap<String, usize>,
    pub dimension: usize,
    pub embedder_id: String,
    pub graph_persisted: bool,
    pub disk_bytes: u64,
}

pub struct RecallStore {
    promotion_lock: tokio::sync::Mutex<()>,
    db: Arc<Database>,
    dir: PathBuf,
    config: RecallConfig,
    embedder_override: RwLock<Option<String>>,
    degraded: bool,
    state: RwLock<RecallState>,
    index_mutations: AtomicU64,
    persist_lock: std::sync::Mutex<()>,
}

fn read_record(
    rt: &impl ReadableTable<&'static str, &'static str>,
    id: &str,
) -> Result<Option<Record>> {
    Ok(rt
        .get(id)?
        .and_then(|v| serde_json::from_str::<Record>(v.value()).ok()))
}

fn read_qvec(
    vt: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<QuantizedVector>> {
    Ok(vt
        .get(id)?
        .and_then(|b| QuantizedVector::from_bytes(b.value())))
}

fn read_opt_u64_meta(
    mt: &impl ReadableTable<&'static str, &'static str>,
    key: &str,
) -> Result<Option<u64>> {
    Ok(mt.get(key)?.and_then(|v| v.value().parse().ok()))
}

fn read_u64_meta(mt: &impl ReadableTable<&'static str, &'static str>, key: &str) -> Result<u64> {
    Ok(read_opt_u64_meta(mt, key)?.unwrap_or(0))
}

impl RecallStore {
    /// Open or create the store under `data_dir`.
    pub fn open(data_dir: impl AsRef<Path>, config: RecallConfig) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), config, false)
    }

    /// Like [`Self::open`], falling back to an in-memory store when locked elsewhere.
    pub fn open_or_degraded(data_dir: impl AsRef<Path>, config: RecallConfig) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), config, true)
    }

    /// `true` when this handle runs on the in-memory fallback.
    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    fn open_inner(dir: &Path, config: RecallConfig, allow_degraded: bool) -> Result<Self> {
        let dir = dir.to_path_buf();
        std::fs::create_dir_all(&dir).wrap_err("failed to create data directory")?;
        let (db, degraded) = match Database::create(dir.join("recall.redb")) {
            Ok(db) => (db, false),
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if allow_degraded => {
                tracing::warn!(
                    path = %dir.join("recall.redb").display(),
                    "recall store already held by another process; using an in-memory \
                     fallback (nothing ingested by this process is persisted)"
                );
                let db = Database::builder()
                    .create_with_backend(redb::backends::InMemoryBackend::new())
                    .wrap_err("failed to open in-memory recall store")?;
                (db, true)
            }
            Err(e) => return Err(eyre::Report::new(e).wrap_err("failed to open recall.redb")),
        };
        let tables_exist = {
            let txn = db.begin_read()?;
            txn.open_table(RECORDS_TABLE).is_ok()
                && txn.open_table(VECTORS_TABLE).is_ok()
                && txn.open_table(META_TABLE).is_ok()
        };
        if !tables_exist {
            let txn = db.begin_write()?;
            let _ = txn.open_table(RECORDS_TABLE)?;
            let _ = txn.open_table(VECTORS_TABLE)?;
            let _ = txn.open_table(META_TABLE)?;
            txn.commit()?;
        }
        let mut store = Self {
            promotion_lock: tokio::sync::Mutex::new(()),
            db: Arc::new(db),
            dir,
            config,
            embedder_override: RwLock::new(None),
            degraded,
            state: RwLock::new(RecallState {
                index: HybridIndex::new(0),
                meta: HashMap::new(),
                generation: 0,
                state_rev: 0,
                graph_persisted: false,
            }),
            index_mutations: AtomicU64::new(0),
            persist_lock: std::sync::Mutex::new(()),
        };
        store.load()?;
        Ok(store)
    }

    pub fn config(&self) -> &RecallConfig {
        &self.config
    }

    pub fn dimension(&self) -> usize {
        self.config.dimension
    }

    /// The embedder this store's vectors come from (`provider/model`), empty
    /// when none is configured.
    pub fn embedder_id(&self) -> String {
        self.embedder_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| self.config.embedder_id.clone())
    }

    /// Adopt a deferred model's real id before writing vectors. This keeps
    /// first-run backfill valid when the next startup opens with the model ready.
    pub fn adopt_embedder(&self, embedder_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut st = self.state.write().unwrap();
            let rev = st.bump_state_rev();
            let mut mt = txn.open_table(META_TABLE)?;
            mt.insert("embedder", embedder_id)?;
            mt.insert("dimension", self.config.dimension.to_string().as_str())?;
            mt.insert("state_rev", rev.to_string().as_str())?;
        }
        txn.commit()?;
        *self
            .embedder_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(embedder_id.to_string());
        Ok(())
    }

    fn index_dir(&self) -> PathBuf {
        self.dir.join(INDEX_DIR)
    }

    fn is_hot(&self, timestamp: DateTime<Utc>, visits: u32, now: DateTime<Utc>) -> bool {
        visits > 0 || (now - timestamp).num_days() <= self.config.hot_days
    }

    /// Commit only the state revision without touching stored embedder geometry
    /// (safe for keyless CLI handles such as `octos memory promote`).
    fn write_state_rev(txn: &redb::WriteTransaction, state_rev: u64) -> Result<()> {
        let mut mt = txn.open_table(META_TABLE)?;
        mt.insert("state_rev", state_rev.to_string().as_str())?;
        Ok(())
    }

    /// Commit the generation, state revision, and geometry with the same
    /// transaction that changed vectors, so a crash before the next dump is
    /// detected on open as a manifest/database mismatch rather than accepted
    /// silently.
    fn write_meta(
        &self,
        txn: &redb::WriteTransaction,
        generation: u64,
        state_rev: u64,
    ) -> Result<()> {
        let mut mt = txn.open_table(META_TABLE)?;
        mt.insert("embedder", self.embedder_id().as_str())?;
        mt.insert("dimension", self.config.dimension.to_string().as_str())?;
        mt.insert("generation", generation.to_string().as_str())?;
        mt.insert("state_rev", state_rev.to_string().as_str())?;
        Ok(())
    }

    fn read_vectors(
        txn: &redb::ReadTransaction,
        dim: usize,
    ) -> Result<HashMap<String, QuantizedVector>> {
        let vt = txn.open_table(VECTORS_TABLE)?;
        let mut out = HashMap::new();
        for entry in vt.iter()? {
            let (k, v) = entry?;
            if let Some(q) = QuantizedVector::from_bytes(v.value())
                && q.dimension() == dim
            {
                out.insert(k.value().to_string(), q);
            }
        }
        Ok(out)
    }

    fn build_index(
        &self,
        records: &[Record],
        vectors: &HashMap<String, QuantizedVector>,
        now: DateTime<Utc>,
    ) -> (HybridIndex, Vec<bool>) {
        let mut index = HybridIndex::new(self.config.dimension);
        let mut is_resident = Vec::with_capacity(records.len());
        let mut resident = 0usize;
        let mut text_buf = String::with_capacity(256);
        for r in records {
            let vec = (self.is_hot(r.timestamp, r.visits, now)
                && resident < self.config.max_resident_vectors)
                .then(|| vectors.get(&r.id).map(QuantizedVector::to_f32))
                .flatten();
            resident += usize::from(vec.is_some());
            r.write_index_text(&mut text_buf);
            index.insert(&r.id, &text_buf, vec.as_deref());
            is_resident.push(vec.is_some());
        }
        (index, is_resident)
    }

    fn encode_snapshot(
        embedder_id: String,
        dimension: usize,
        st: &RecallState,
        has_hnsw: bool,
    ) -> Result<Option<Vec<u8>>> {
        let Some(bm25) = st.index.snapshot_bm25() else {
            return Ok(None);
        };
        let mut sources = Vec::new();
        let mut source_to_idx: HashMap<&str, u32> = HashMap::new();
        let mut meta = Vec::with_capacity(st.meta.len());
        for id in st.index.live_ids() {
            let Some(m) = st.meta.get(id) else {
                return Ok(None);
            };
            let idx = if let Some(&i) = source_to_idx.get(m.source.as_str()) {
                i
            } else {
                let Ok(i) = u32::try_from(sources.len()) else {
                    return Ok(None);
                };
                sources.push(m.source.clone());
                source_to_idx.insert(m.source.as_str(), i);
                i
            };
            meta.push(m.to_wire(idx));
        }
        if meta.len() != st.meta.len() {
            return Ok(None);
        }
        let header = SnapshotHeader {
            magic: SNAPSHOT_MAGIC,
            version: SNAPSHOT_VERSION,
            embedder_id,
            dimension,
            generation: st.generation,
            state_rev: st.state_rev,
            has_hnsw,
        };
        let body = SnapshotBody {
            sources,
            meta,
            bm25,
        };
        let opts = bincode::DefaultOptions::new().with_fixint_encoding();
        let header_size = opts.serialized_size(&header)?;
        let body_size = opts.serialized_size(&body)?;
        if header_size > MAX_SNAPSHOT_HEADER_BYTES
            || header_size.saturating_add(body_size) > MAX_SNAPSHOT_BYTES
        {
            tracing::warn!(
                header_bytes = header_size,
                total_bytes = header_size.saturating_add(body_size),
                max_bytes = MAX_SNAPSHOT_BYTES,
                "recall snapshot exceeds size cap, skipping snapshot persist"
            );
            return Ok(None);
        }
        let mut bytes = Vec::with_capacity((header_size + body_size) as usize);
        opts.with_limit(MAX_SNAPSHOT_HEADER_BYTES)
            .serialize_into(&mut bytes, &header)?;
        opts.with_limit(MAX_SNAPSHOT_BYTES - header_size)
            .serialize_into(&mut bytes, &body)?;
        Ok(Some(bytes))
    }

    fn try_load_snapshot(
        &self,
        embedder_cfg: &str,
        generation: u64,
        state_rev: u64,
    ) -> Result<Option<RecallState>> {
        let dir = self.index_dir();
        let path = dir.join(SNAPSHOT_FILE);
        // Pre-open check: reject symlinks, FIFOs/devices/dirs (opening a FIFO
        // would block), and oversized files before opening or reading anything.
        let path_meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !path_meta.is_file() {
            eyre::bail!("recall snapshot path is not a regular file");
        }
        if path_meta.len() > MAX_SNAPSHOT_BYTES {
            eyre::bail!(
                "recall snapshot size ({} bytes) exceeds cap ({MAX_SNAPSHOT_BYTES} bytes)",
                path_meta.len()
            );
        }
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Re-check on the open descriptor (fstat) to close lstat-to-open races
        // before reading or allocating any snapshot buffer.
        let fd_meta = file.metadata()?;
        if !fd_meta.is_file() {
            eyre::bail!("recall snapshot descriptor is not a regular file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
                eyre::bail!("recall snapshot path changed during open");
            }
        }
        if fd_meta.len() > MAX_SNAPSHOT_BYTES {
            eyre::bail!(
                "recall snapshot size ({} bytes) exceeds cap ({MAX_SNAPSHOT_BYTES} bytes)",
                fd_meta.len()
            );
        }
        let mut reader = CountingReader {
            inner: BufReader::with_capacity(8 * 1024, file),
            bytes_read: 0,
        };
        let header: SnapshotHeader = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .allow_trailing_bytes()
            .with_limit(MAX_SNAPSHOT_HEADER_BYTES)
            .deserialize_from(&mut reader)?;
        if header.magic != SNAPSHOT_MAGIC
            || header.version != SNAPSHOT_VERSION
            || header.embedder_id != embedder_cfg
            || header.dimension != self.config.dimension
            || header.generation != generation
            || header.state_rev != state_rev
        {
            return Ok(None);
        }
        let header_bytes = reader.bytes_read;
        if header_bytes > MAX_SNAPSHOT_HEADER_BYTES || header_bytes > MAX_SNAPSHOT_BYTES {
            eyre::bail!("recall snapshot header exceeded cap ({MAX_SNAPSHOT_HEADER_BYTES} bytes)");
        }
        let remaining_cap = MAX_SNAPSHOT_BYTES - header_bytes;
        let initial_cap = fd_meta
            .len()
            .saturating_sub(header_bytes)
            .min(remaining_cap)
            .min(MAX_SNAPSHOT_PREALLOC_BYTES) as usize;
        let mut body_bytes = Vec::with_capacity(initial_cap);
        reader
            .inner
            .take(remaining_cap.saturating_add(1))
            .read_to_end(&mut body_bytes)?;
        if body_bytes.len() as u64 > remaining_cap {
            eyre::bail!("recall snapshot exceeded cap ({MAX_SNAPSHOT_BYTES} bytes) while reading");
        }
        let decode_body = || -> Result<(HybridIndex, HashMap<String, Meta>)> {
            let body: SnapshotBody = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .reject_trailing_bytes()
                .with_limit(remaining_cap)
                .deserialize(&body_bytes)?;
            let index = HybridIndex::from_snapshot(self.config.dimension, body.bm25, None)?;
            if body.meta.len() != index.live_docs() {
                eyre::bail!("recall snapshot meta count mismatch");
            }
            let mut meta = HashMap::with_capacity(body.meta.len());
            for (id, wire) in index.live_ids().zip(body.meta) {
                meta.insert(id.to_owned(), Meta::from_wire(wire, &body.sources)?);
            }
            Ok((index, meta))
        };
        let (index, meta) = if header.has_hnsw {
            let (hnsw_res, body_res) = std::thread::scope(|s| {
                let hnsw_handle = s.spawn(|| HybridIndex::load_hnsw(&dir, GRAPH_BASENAME));
                let body_res = decode_body();
                let hnsw_res = hnsw_handle
                    .join()
                    .unwrap_or_else(|_| Err(eyre::eyre!("hnsw reload thread panicked")));
                (hnsw_res, body_res)
            });
            let (mut index, meta) = body_res?;
            index.set_hnsw(hnsw_res?);
            (index, meta)
        } else {
            let (index, meta) = decode_body()?;
            if index.has_live_embeddings() {
                eyre::bail!("recall snapshot has live embeddings without HNSW graph");
            }
            (index, meta)
        };
        Ok(Some(RecallState {
            index,
            meta,
            generation,
            state_rev,
            graph_persisted: header.has_hnsw,
        }))
    }

    fn load(&mut self) -> Result<()> {
        let embedder_cfg = self.embedder_id();
        // Fast path: check META_TABLE and emptiness before scanning RECORDS_TABLE
        // or VECTORS_TABLE. On a valid persisted snapshot this avoids full-table
        // JSON reparsing and BM25 re-tokenization (#2390).
        let (
            stored_embedder,
            stored_dimension,
            generation,
            db_state_rev,
            records_empty,
            vectors_empty,
        ) = {
            let txn = self.db.begin_read()?;
            let mt = txn.open_table(META_TABLE)?;
            let rt = txn.open_table(RECORDS_TABLE)?;
            let vt = txn.open_table(VECTORS_TABLE)?;
            (
                mt.get("embedder")?
                    .map(|v| v.value().to_string())
                    .unwrap_or_default(),
                read_u64_meta(&mt, "dimension")? as usize,
                read_u64_meta(&mt, "generation")?,
                read_opt_u64_meta(&mt, "state_rev")?,
                rt.is_empty()?,
                vt.is_empty()?,
            )
        };
        if records_empty && vectors_empty {
            *self.state.write().unwrap() = RecallState {
                index: HybridIndex::new(self.config.dimension),
                meta: HashMap::new(),
                generation,
                state_rev: db_state_rev.unwrap_or(0),
                graph_persisted: false,
            };
            return Ok(());
        }
        if let Some(state_rev) = db_state_rev
            && stored_embedder == embedder_cfg
            && (stored_dimension == self.config.dimension
                || (stored_dimension == 0 && vectors_empty))
        {
            match self.try_load_snapshot(&embedder_cfg, generation, state_rev) {
                Ok(Some(loaded)) => {
                    let record_count = loaded.meta.len();
                    let graph_persisted = loaded.graph_persisted;
                    *self.state.write().unwrap() = loaded;
                    tracing::debug!(
                        records = record_count,
                        graph_persisted,
                        "opened recall store from persisted snapshot"
                    );
                    return Ok(());
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("recall snapshot reload failed, falling back to full load: {e}")
                }
            }
        }

        let now = Utc::now();
        let (records, valid_vec_ids, total_vectors, stored_embedder, generation, mut state_rev) = {
            let txn = self.db.begin_read()?;
            let records = Self::records_from_snapshot(&txn)?;
            let vt = txn.open_table(VECTORS_TABLE)?;
            let mt = txn.open_table(META_TABLE)?;
            let stored_embedder = mt
                .get("embedder")?
                .map(|v| v.value().to_string())
                .unwrap_or_default();
            let generation = read_u64_meta(&mt, "generation")?;
            let state_rev = read_u64_meta(&mt, "state_rev")?;
            let embedder_ok = stored_embedder == embedder_cfg;
            let (mut valid_ids, mut total) = (HashSet::with_capacity(records.len()), 0usize);
            for entry in vt.iter()? {
                let (k, v) = entry?;
                if let Some(dim) = QuantizedVector::header_dim(v.value()) {
                    total += 1;
                    if embedder_ok && dim == self.config.dimension {
                        valid_ids.insert(k.value().to_string());
                    }
                }
            }
            (
                records,
                valid_ids,
                total,
                stored_embedder,
                generation,
                state_rev,
            )
        };

        let vectors_valid = valid_vec_ids.len() == total_vectors;
        if !vectors_valid {
            // Stored vectors from another embedder or width are unusable HERE,
            // but foreign vectors are never deleted by a handle without an
            // embedder (`octos memory promote`, a keyless CLI) — they are
            // simply ignored and overwritten by the next embedding.
            tracing::warn!(
                stored = %stored_embedder,
                configured = %embedder_cfg,
                usable = valid_vec_ids.len(),
                total = total_vectors,
                "recall vectors from another embedder/width are ignored until re-embedded (`octos memory reindex`)"
            );
            // Only a process that will WRITE vectors with a new embedder adopts
            // the store: it purges the foreign vectors (they are about to be
            // re-embedded) and records its geometry. A handle without an
            // embedder leaves both the vectors and the recorded geometry untouched.
            if !embedder_cfg.is_empty() && !self.degraded {
                let txn = self.db.begin_write()?;
                {
                    let mut vt = txn.open_table(VECTORS_TABLE)?;
                    let mut mt = txn.open_table(META_TABLE)?;
                    let foreign: Vec<String> = vt
                        .iter()?
                        .filter_map(|e| {
                            let (k, _) = e.ok()?;
                            (!valid_vec_ids.contains(k.value())).then(|| k.value().to_string())
                        })
                        .collect();
                    for id in &foreign {
                        vt.remove(id.as_str())?;
                    }
                    state_rev += 1;
                    mt.insert("embedder", embedder_cfg.as_str())?;
                    mt.insert("dimension", self.config.dimension.to_string().as_str())?;
                    mt.insert("state_rev", state_rev.to_string().as_str())?;
                    tracing::info!(
                        purged = foreign.len(),
                        "recall: adopted the store for a new embedder"
                    );
                }
                txn.commit()?;
            }
        }

        let mut meta: HashMap<String, Meta> = HashMap::with_capacity(records.len());
        for r in &records {
            meta.insert(
                r.id.clone(),
                Meta::from_record(r, valid_vec_ids.contains(&r.id), false),
            );
        }
        let manifest: Option<Manifest> = std::fs::read(self.index_dir().join(MANIFEST_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let mut index = HybridIndex::new(self.config.dimension);
        let mut reloaded = false;
        let mut by_id: HashMap<&str, &Record> = HashMap::with_capacity(records.len());
        for r in &records {
            by_id.insert(r.id.as_str(), r);
        }
        if let Some(m) = manifest.filter(|m| {
            vectors_valid
                && m.embedder_id == embedder_cfg
                && m.dimension == self.config.dimension
                && m.generation == generation
                && m.layout
                    .iter()
                    .all(|(id, _)| id.is_empty() || by_id.contains_key(id.as_str()))
        }) {
            match HybridIndex::load_hnsw(&self.index_dir(), GRAPH_BASENAME) {
                Ok(hnsw) => {
                    index.attach_hnsw_with(hnsw, &m.layout, |id, buf| {
                        buf.clear();
                        if let Some(r) = by_id.get(id) {
                            r.write_index_text(buf);
                        }
                    })?;
                    // Records written after the dump (same generation ⇒ no
                    // vectors involved) are indexed BM25-only. The layout set
                    // is built once: a linear walk per record is
                    // O(records × layout) — ~1.5×10⁸ comparisons at the
                    // ADR's 15k × 10k scale — and threatens the <1 s
                    // cold-start budget (#2390).
                    let mut laid_out = HashSet::with_capacity(m.layout.len());
                    for (id, has_vector) in &m.layout {
                        laid_out.insert(id.as_str());
                        if let Some(mm) = meta.get_mut(id) {
                            mm.resident = *has_vector;
                        }
                    }
                    let mut text_buf = String::with_capacity(256);
                    for r in &records {
                        if !laid_out.contains(r.id.as_str()) {
                            r.write_index_text(&mut text_buf);
                            index.insert(&r.id, &text_buf, None);
                        }
                    }
                    reloaded = true;
                }
                Err(e) => tracing::warn!("recall graph reload failed, rebuilding: {e}"),
            }
        }
        if !reloaded {
            let vectors = if stored_embedder == embedder_cfg {
                Self::read_vectors(&self.db.begin_read()?, self.config.dimension)?
            } else {
                HashMap::new()
            };
            let (built, residents) = self.build_index(&records, &vectors, now);
            index = built;
            for (r, is_res) in records.iter().zip(residents) {
                if let Some(mm) = meta.get_mut(&r.id) {
                    mm.resident = is_res;
                }
            }
        }

        *self.state.write().unwrap() = RecallState {
            index,
            meta,
            generation,
            state_rev,
            graph_persisted: reloaded,
        };
        if !reloaded {
            self.persist_index()?;
        }
        tracing::debug!(
            records = records.len(),
            vectors = valid_vec_ids.len(),
            reloaded,
            "opened recall store"
        );
        Ok(())
    }

    /// Dump the graph, write the manifest, and persist the binary BM25+Meta
    /// snapshot for fast reopen.
    pub fn persist_index(&self) -> Result<()> {
        if self.degraded {
            return Ok(());
        }
        let _serial = self.persist_lock.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.index_dir();
        std::fs::create_dir_all(&dir)?;
        // Invalidate previous snapshot/manifest before overwriting the HNSW
        // files so a crash mid-dump cannot pair new graph bytes with an old
        // snapshot/manifest.
        let _ = std::fs::remove_file(dir.join(SNAPSHOT_FILE));
        let _ = std::fs::remove_file(dir.join(MANIFEST_FILE));
        let embedder_id = self.embedder_id();
        let (dumped, layout, generation, state_rev, meta_empty, snapshot_bytes) = {
            let st = self.state.read().unwrap();
            let dumped = st.index.dump_hnsw(&dir, GRAPH_BASENAME)?;
            let layout = dumped.then(|| st.index.layout());
            let meta_empty = st.meta.is_empty();
            let snapshot_bytes = if dumped || !meta_empty {
                Self::encode_snapshot(embedder_id.clone(), self.config.dimension, &st, dumped)?
            } else {
                None
            };
            (
                dumped,
                layout,
                st.generation,
                st.state_rev,
                meta_empty,
                snapshot_bytes,
            )
        };
        if !dumped && meta_empty {
            self.state.write().unwrap().graph_persisted = false;
            return Ok(());
        }
        if let Some(bytes) = snapshot_bytes {
            let tmp = dir.join(format!("{SNAPSHOT_FILE}.{}.tmp", std::process::id()));
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, dir.join(SNAPSHOT_FILE))?;
        }
        if let Some(layout) = layout {
            let manifest = Manifest {
                embedder_id,
                dimension: self.config.dimension,
                generation,
                layout,
            };
            let tmp = dir.join(format!("{MANIFEST_FILE}.{}.tmp", std::process::id()));
            std::fs::write(&tmp, serde_json::to_vec(&manifest)?)?;
            std::fs::rename(&tmp, dir.join(MANIFEST_FILE))?;
        }
        let txn = self.db.begin_write()?;
        let (db_gen, db_rev) = {
            let mt = txn.open_table(META_TABLE)?;
            (
                read_u64_meta(&mt, "generation")?,
                read_u64_meta(&mt, "state_rev")?,
            )
        };
        let stale = db_gen > generation || db_rev > state_rev;
        if !stale {
            if dumped {
                self.write_meta(&txn, generation, state_rev)?;
            } else {
                Self::write_state_rev(&txn, state_rev)?;
            }
        }
        txn.commit()?;
        if stale {
            let _ = std::fs::remove_file(dir.join(SNAPSHOT_FILE));
            if db_gen > generation {
                let _ = std::fs::remove_file(dir.join(MANIFEST_FILE));
            }
        }
        self.state.write().unwrap().graph_persisted = dumped && !stale;
        Ok(())
    }

    /// Rebuild when tombstoned vectors outgrow a quarter of the live graph.
    fn compact_if_needed(&self) -> Result<()> {
        let should = {
            let idx = &self.state.read().unwrap().index;
            (idx.tombstoned_vectors() >= COMPACT_MIN_TOMBSTONES
                && idx.tombstoned_vectors() * 4 > idx.live_vector_points().max(1))
                || (idx.tombstoned_docs() >= COMPACT_MIN_TOMBSTONES
                    && idx.tombstoned_docs() * 4 > idx.live_docs().max(1))
        };
        if should {
            self.rebuild()?;
        }
        Ok(())
    }

    /// Which of `records` would need a fresh vector on upsert: new ids,
    /// changed text/fingerprint, or no usable stored vector. Ingest paths
    /// use this to skip embedding work for unchanged records.
    pub fn needs_vectors(&self, records: &[Record]) -> Result<Vec<bool>> {
        let txn = self.db.begin_read()?;
        let rt = txn.open_table(RECORDS_TABLE)?;
        let st = self.state.read().unwrap();
        let mut out = Vec::with_capacity(records.len());
        for r in records {
            let old = read_record(&rt, &r.id)?;
            let has_vector = st.meta.get(&r.id).is_some_and(|m| m.stored_vector);
            let changed = old.is_none_or(|o| {
                r.fingerprint.is_empty()
                    || o.fingerprint != r.fingerprint
                    || o.index_text() != r.index_text()
            });
            out.push(changed || !has_vector);
        }
        Ok(out)
    }

    /// Insert or update records. `vectors[i]` (any width ≥ `dimension`) is
    /// truncated and quantised; records whose `fingerprint` is unchanged
    /// keep their stored vector and are reported as unchanged.
    pub fn upsert(
        &self,
        mut records: Vec<Record>,
        vectors: Vec<Option<Vec<f32>>>,
    ) -> Result<UpsertReport> {
        let now = Utc::now();
        let mut report = UpsertReport::default();
        let txn = self.db.begin_write()?;
        let existing: HashMap<String, Record> = {
            let rt = txn.open_table(RECORDS_TABLE)?;
            let mut m = HashMap::new();
            for r in &records {
                if let Some(old) = read_record(&rt, &r.id)? {
                    m.insert(r.id.clone(), old);
                }
            }
            m
        };
        let mut vector_changes = false;
        {
            let mut rt = txn.open_table(RECORDS_TABLE)?;
            let mut vt = txn.open_table(VECTORS_TABLE)?;
            let mut st_guard = self.state.write().unwrap();
            let st = &mut *st_guard;
            let mut text_buf = String::with_capacity(256);
            for (i, r) in records.iter_mut().enumerate() {
                r.clamp();
                if r.id.trim().is_empty() {
                    continue;
                }
                let vector = vectors.get(i).and_then(Option::as_ref);
                let old = existing.get(&r.id);
                if let Some(old) = old {
                    r.visits = r.visits.max(old.visits);
                    r.last_visit = r.last_visit.or(old.last_visit);
                    r.promoted = r.promoted || old.promoted;
                }
                r.write_index_text(&mut text_buf);
                let text_changed = old.is_some_and(|o| o.index_text() != text_buf);
                let unchanged = old.is_some_and(|o| {
                    !r.fingerprint.is_empty() && o.fingerprint == r.fingerprint && !text_changed
                });
                let mut had_vector = st.meta.get(&r.id).is_some_and(|m| m.stored_vector);
                if unchanged && (vector.is_none() || had_vector) {
                    report.unchanged += 1;
                    continue;
                }
                r.updated_at = now;
                rt.insert(r.id.as_str(), serde_json::to_string(&*r)?.as_str())?;
                let stored_q = match vector {
                    Some(v) if v.len() >= self.config.dimension => {
                        let q = QuantizedVector::from_f32(&mrl_truncate(v, self.config.dimension));
                        vt.insert(r.id.as_str(), q.to_bytes().as_slice())?;
                        report.vectors_stored += 1;
                        Some(q)
                    }
                    Some(v) => {
                        tracing::warn!(id = %r.id, got = v.len(), want = self.config.dimension, "vector too narrow for the recall index — stored BM25-only");
                        None
                    }
                    None => None,
                };
                if stored_q.is_none() && text_changed && had_vector {
                    vt.remove(r.id.as_str())?;
                    had_vector = false;
                }
                let was_resident = st.meta.get(&r.id).is_some_and(|m| m.resident);
                st.index.remove(&r.id);
                let can_reside = self.is_hot(r.timestamp, r.visits, now)
                    && st.index.live_vector_points() < self.config.max_resident_vectors;
                let resident_vec = match (&stored_q, had_vector) {
                    (Some(q), _) if can_reside => Some(q.to_f32()),
                    (None, true) if can_reside => read_qvec(&vt, &r.id)?.map(|q| q.to_f32()),
                    _ => None,
                };
                st.index.insert(&r.id, &text_buf, resident_vec.as_deref());
                vector_changes |= stored_q.is_some() || was_resident || resident_vec.is_some();
                st.meta.insert(
                    r.id.clone(),
                    Meta::from_record(r, stored_q.is_some() || had_vector, resident_vec.is_some()),
                );
                if old.is_some() {
                    report.updated += 1;
                } else {
                    report.inserted += 1;
                }
            }
            if vector_changes {
                let g = st.bump_generation();
                let rev = st.bump_state_rev();
                self.write_meta(&txn, g, rev)?;
            } else if report.inserted + report.updated > 0 {
                let rev = st.bump_state_rev();
                Self::write_state_rev(&txn, rev)?;
            }
            if report.inserted + report.updated > 0 {
                self.index_mutations.fetch_add(1, Ordering::Relaxed);
            }
        }
        txn.commit()?;
        if report.inserted + report.updated > 0 {
            self.compact_if_needed()?;
        }
        Ok(report)
    }

    /// Remove records (and their vectors). Returns how many existed.
    pub fn delete(&self, ids: &[String]) -> Result<usize> {
        let removed =
            self.delete_in_transaction(self.db.begin_write()?, ids.iter().map(String::as_str))?;
        if removed > 0 {
            self.compact_if_needed()?;
        }
        Ok(removed)
    }

    fn delete_in_transaction<'a>(
        &self,
        txn: redb::WriteTransaction,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<usize> {
        let mut removed = Vec::new();
        {
            let mut rt = txn.open_table(RECORDS_TABLE)?;
            let mut vt = txn.open_table(VECTORS_TABLE)?;
            for id in ids {
                if rt.remove(id)?.is_some() {
                    removed.push(id);
                }
                vt.remove(id)?;
            }
        }
        if removed.is_empty() {
            txn.commit()?;
            return Ok(0);
        }
        let mut st = self
            .state
            .write()
            .map_err(|_| eyre::eyre!("Recall state lock poisoned"))?;
        self.write_meta(&txn, st.generation + 1, st.state_rev + 1)?;
        txn.commit()?;
        for id in &removed {
            st.index.remove(id);
            st.meta.remove(*id);
        }
        st.bump_generation();
        st.bump_state_rev();
        Ok(removed.len())
    }

    /// Count a load: visits + 1, last_visit = now, and make the vector
    /// resident again if it had aged out of the graph.
    pub fn touch(&self, id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut rt = txn.open_table(RECORDS_TABLE)?;
            let Some(mut record) = read_record(&rt, id)? else {
                return Ok(false);
            };
            record.visits = record.visits.saturating_add(1);
            record.last_visit = Some(Utc::now());
            rt.insert(id, serde_json::to_string(&record)?.as_str())?;
            let vt = txn.open_table(VECTORS_TABLE)?;
            let mut st_guard = self.state.write().unwrap();
            let st = &mut *st_guard;
            let mut revived = false;
            if let Some(m) = st.meta.get_mut(id) {
                m.visits = record.visits;
                m.last_visit = record.last_visit;
                if m.stored_vector
                    && !m.resident
                    && st.index.live_vector_points() < self.config.max_resident_vectors
                    && let Some(q) = read_qvec(&vt, id)?
                    && st.index.add_embedding(id, &q.to_f32())
                {
                    m.resident = true;
                    revived = true;
                }
            }
            let rev = st.bump_state_rev();
            if revived {
                let g = st.bump_generation();
                self.write_meta(&txn, g, rev)?;
            } else {
                Self::write_state_rev(&txn, rev)?;
            }
        }
        txn.commit()?;
        Ok(true)
    }

    /// Apply the heat policy: per source, evict vectors from the graph for
    /// the coldest records above the resident budget, and delete the coldest
    /// records above the per-source cap. Real deletes; no tombstone build-up
    /// beyond what the graph needs until the next rebuild.
    pub fn age(&self, now: DateTime<Utc>) -> Result<AgeReport> {
        let mut report = AgeReport::default();
        let half_life = self.config.half_life_days;
        let mut by_source: HashMap<String, Vec<(String, f32)>> = HashMap::new();
        for (id, m) in &self.state.read().unwrap().meta {
            by_source
                .entry(m.source.clone())
                .or_default()
                .push((id.clone(), m.heat(now, half_life)));
        }
        let mut to_delete = Vec::new();
        for list in by_source.values_mut() {
            list.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            if list.len() > self.config.max_records_per_source {
                let excess = list.len() - self.config.max_records_per_source;
                to_delete.extend(list.drain(..excess).map(|(id, _)| id));
            }
        }
        report.records_deleted = self.delete(&to_delete)?;
        let (evict, admit) = {
            let st = self.state.read().unwrap();
            let mut with_vec: Vec<(String, f32)> = by_source
                .into_values()
                .flatten()
                .filter(|(id, _)| st.meta.get(id).is_some_and(|m| m.stored_vector))
                .collect();
            with_vec.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            with_vec.truncate(self.config.max_resident_vectors);
            let desired: HashSet<String> = with_vec.into_iter().map(|(id, _)| id).collect();
            let resident: HashSet<String> = st
                .meta
                .iter()
                .filter(|(_, m)| m.resident)
                .map(|(id, _)| id.clone())
                .collect();
            (
                resident.difference(&desired).cloned().collect::<Vec<_>>(),
                desired.difference(&resident).cloned().collect::<Vec<_>>(),
            )
        };
        let mut admitted = 0usize;
        if !evict.is_empty() || !admit.is_empty() {
            let evict_records = self.records_by_ids(&evict)?;
            let txn = self.db.begin_write()?;
            {
                let vt = txn.open_table(VECTORS_TABLE)?;
                let mut st_guard = self.state.write().unwrap();
                let st = &mut *st_guard;
                let mut text_buf = String::with_capacity(256);
                for r in evict_records {
                    r.write_index_text(&mut text_buf);
                    st.index.remove(&r.id);
                    st.index.insert(&r.id, &text_buf, None);
                    if let Some(m) = st.meta.get_mut(&r.id) {
                        m.resident = false;
                    }
                    report.vectors_evicted += 1;
                }
                for id in &admit {
                    if st.index.live_vector_points() >= self.config.max_resident_vectors {
                        break;
                    }
                    if let Some(q) = read_qvec(&vt, id)?
                        && st.index.add_embedding(id, &q.to_f32())
                    {
                        if let Some(m) = st.meta.get_mut(id) {
                            m.resident = true;
                        }
                        admitted += 1;
                    }
                }
                let g = st.bump_generation();
                let rev = st.bump_state_rev();
                self.write_meta(&txn, g, rev)?;
            }
            txn.commit()?;
        }
        if report.vectors_evicted > 0 || admitted > 0 {
            self.compact_if_needed()?;
        }
        Ok(report)
    }

    /// Rebuild the graph from stored vectors (after aging, an embedder
    /// change or a crash) and persist it.
    pub fn rebuild(&self) -> Result<()> {
        for _ in 0..4 {
            if self.try_rebuild()? {
                return Ok(());
            }
        }
        tracing::warn!("recall: rebuild kept racing with ingest; keeping the live index");
        Ok(())
    }

    /// One rebuild attempt: install only if neither vector generation nor
    /// the BM25 upsert epoch changed since the database snapshot.
    fn try_rebuild(&self) -> Result<bool> {
        let now = Utc::now();
        let (started_at, mutations, txn) = {
            let _writer = self.db.begin_write()?;
            (
                self.state.read().unwrap().generation,
                self.index_mutations.load(Ordering::Relaxed),
                self.db.begin_read()?,
            )
        };
        let records = Self::records_from_snapshot(&txn)?;
        let vectors = Self::read_vectors(&txn, self.config.dimension)?;
        drop(txn);
        let (index, residents) = self.build_index(&records, &vectors, now);
        {
            let mut st_guard = self.state.write().unwrap();
            let st = &mut *st_guard;
            if st.generation != started_at
                || self.index_mutations.load(Ordering::Relaxed) != mutations
            {
                return Ok(false);
            }
            for (r, is_res) in records.iter().zip(residents) {
                if let Some(m) = st.meta.get_mut(&r.id) {
                    m.resident = is_res;
                    m.stored_vector = vectors.contains_key(&r.id);
                }
            }
            st.index = index;
            st.bump_generation();
            st.bump_state_rev();
        }
        self.persist_index()?;
        Ok(true)
    }

    pub fn get(&self, id: &str) -> Result<Option<Record>> {
        read_record(&self.db.begin_read()?.open_table(RECORDS_TABLE)?, id)
    }

    fn records_by_ids(&self, ids: &[String]) -> Result<Vec<Record>> {
        let txn = self.db.begin_read()?;
        let rt = txn.open_table(RECORDS_TABLE)?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(r) = read_record(&rt, id)? {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn all_records(&self) -> Result<Vec<Record>> {
        Self::records_from_snapshot(&self.db.begin_read()?)
    }

    fn records_from_snapshot(txn: &redb::ReadTransaction) -> Result<Vec<Record>> {
        let rt = txn.open_table(RECORDS_TABLE)?;
        let mut out = Vec::new();
        for entry in rt.iter()? {
            let (_, v) = entry?;
            if let Ok(r) = serde_json::from_str::<Record>(v.value()) {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// Records with no stored vector, as `(id, index_text)` ready to embed
    /// (input to `octos memory reindex` and the ingest backfill).
    pub fn records_needing_vectors(&self, limit: usize) -> Result<Vec<(String, String)>> {
        let ids: Vec<String> = {
            let st = self.state.read().unwrap();
            let mut ids: Vec<(&String, DateTime<Utc>)> = st
                .meta
                .iter()
                .filter(|(_, m)| !m.stored_vector)
                .map(|(id, m)| (id, m.timestamp))
                .collect();
            ids.sort_by_key(|&(_, ts)| std::cmp::Reverse(ts));
            ids.into_iter()
                .take(limit)
                .map(|(id, _)| id.clone())
                .collect()
        };
        Ok(self
            .records_by_ids(&ids)?
            .into_iter()
            .map(|r| {
                let text = r.index_text();
                (r.id, text)
            })
            .collect())
    }

    /// Store a vector for an existing record (backfill path).
    pub fn store_vector(&self, id: &str, vector: &[f32]) -> Result<bool> {
        let Some(record) = self.get(id)? else {
            return Ok(false);
        };
        if vector.len() < self.config.dimension {
            eyre::bail!(
                "vector too narrow: {} < {}",
                vector.len(),
                self.config.dimension
            );
        }
        let q = QuantizedVector::from_f32(&mrl_truncate(vector, self.config.dimension));
        let now = Utc::now();
        let txn = self.db.begin_write()?;
        {
            let mut vt = txn.open_table(VECTORS_TABLE)?;
            vt.insert(id, q.to_bytes().as_slice())?;
            let mut st_guard = self.state.write().unwrap();
            let st = &mut *st_guard;
            if !st.index.contains(id) {
                st.index.insert(id, &record.index_text(), None);
            }
            let resident = self.is_hot(record.timestamp, record.visits, now)
                && st.index.live_vector_points() < self.config.max_resident_vectors
                && st.index.add_embedding(id, &q.to_f32());
            if let Some(m) = st.meta.get_mut(id) {
                m.stored_vector = true;
                m.resident = resident;
            }
            let g = st.bump_generation();
            let rev = st.bump_state_rev();
            self.write_meta(&txn, g, rev)?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// Two-stage retrieval, stage one: rank records by hybrid score, apply
    /// the filter, return the best `limit` with their abstracts. Stage two
    /// is [`Self::get`] / the caller's `memory_load`.
    pub fn search(
        &self,
        query: &str,
        query_vector: Option<&[f32]>,
        filter: &SearchFilter,
    ) -> Result<Vec<Hit>> {
        let limit = filter.limit.clamp(1, 200);
        let truncated = query_vector.map(|v| mrl_truncate(v, self.config.dimension));
        let has_filter = !filter.kinds.is_empty()
            || !filter.sources.is_empty()
            || filter.since.is_some()
            || filter.until.is_some();
        let filtered: Vec<(String, f32)> = {
            let st = self.state.read().unwrap();
            let total = st.index.len().max(1);
            let mut pool = limit * 6;
            loop {
                let candidates = st.index.search_scored(query, truncated.as_deref(), pool);
                let considered = candidates.len();
                let matched: Vec<(String, f32)> = candidates
                    .into_iter()
                    .filter(|(id, _)| {
                        st.meta.get(id).is_some_and(|m| {
                            (filter.kinds.is_empty() || filter.kinds.contains(&m.kind))
                                && (filter.sources.is_empty() || filter.sources.contains(&m.source))
                                && filter.since.is_none_or(|t| m.timestamp >= t)
                                && filter.until.is_none_or(|t| m.timestamp <= t)
                        })
                    })
                    .map(|(id, s)| (id, s.combined))
                    .take(limit)
                    .collect();
                if !has_filter || matched.len() >= limit || pool >= total || considered < pool {
                    break matched;
                }
                pool = (pool * 4).min(total);
            }
        };
        let txn = self.db.begin_read()?;
        let rt = txn.open_table(RECORDS_TABLE)?;
        let mut hits = Vec::with_capacity(filtered.len());
        for (id, score) in filtered {
            if let Some(r) = read_record(&rt, &id)? {
                hits.push(Hit {
                    score,
                    id: r.id,
                    kind: r.kind,
                    source: r.source,
                    title: r.title,
                    abstract_: r.abstract_,
                    timestamp: r.timestamp,
                    trust: r.trust,
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.timestamp.cmp(&a.timestamp))
        });
        Ok(hits)
    }

    /// Documents hot enough to be worth distilling into Knowledge: not yet
    /// promoted, visited at least `min_visits` times, hottest first.
    pub fn nominate(&self, min_visits: u32, limit: usize) -> Result<Vec<Record>> {
        self.nominate_from_sources(min_visits, limit, &[])
    }

    /// Serialize selection through marking across concurrent promotion callers.
    /// The database already excludes a second process opening this store.
    pub async fn lock_promotion(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.promotion_lock.lock().await
    }

    /// Source filtering happens before ranking and limiting. Empty = all.
    pub fn nominate_from_sources(
        &self,
        min_visits: u32,
        limit: usize,
        sources: &[String],
    ) -> Result<Vec<Record>> {
        let now = Utc::now();
        let half_life = self.config.half_life_days;
        let ids: Vec<String> = {
            let st = self.state.read().unwrap();
            let mut scored: Vec<(&String, f32)> = st
                .meta
                .iter()
                .filter(|(_, m)| {
                    m.kind == RecordKind::Document
                        && !m.promoted
                        && m.visits >= min_visits.max(1)
                        && (sources.is_empty() || sources.contains(&m.source))
                })
                .map(|(id, m)| (id, m.heat(now, half_life)))
                .collect();
            scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            scored
                .into_iter()
                .take(limit)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut records = self.records_by_ids(&ids)?;
        records.sort_by(|a, b| {
            b.heat(now, half_life)
                .partial_cmp(&a.heat(now, half_life))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(records)
    }

    pub fn mark_promoted(&self, ids: &[String]) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut records = self.records_by_ids(ids)?;
        let n = records.len();
        {
            let mut rt = txn.open_table(RECORDS_TABLE)?;
            let mut st_guard = self.state.write().unwrap();
            let st = &mut *st_guard;
            for r in &mut records {
                r.promoted = true;
                rt.insert(r.id.as_str(), serde_json::to_string(&*r)?.as_str())?;
                if let Some(m) = st.meta.get_mut(&r.id) {
                    m.promoted = true;
                }
            }
            if n > 0 {
                let rev = st.bump_state_rev();
                Self::write_state_rev(&txn, rev)?;
            }
        }
        txn.commit()?;
        Ok(n)
    }

    pub fn stats(&self) -> RecallStats {
        let st = self.state.read().unwrap();
        let mut s = RecallStats {
            records: st.meta.len(),
            dimension: self.config.dimension,
            embedder_id: self.embedder_id(),
            graph_persisted: st.graph_persisted,
            ..Default::default()
        };
        for m in st.meta.values() {
            s.vectors_stored += usize::from(m.stored_vector);
            s.vectors_resident += usize::from(m.resident);
            *s.by_kind.entry(m.kind.as_str().to_string()).or_default() += 1;
            *s.by_source.entry(m.source.clone()).or_default() += 1;
        }
        s.disk_bytes = std::fs::metadata(self.dir.join("recall.redb")).map_or(0, |m| m.len())
            + std::fs::read_dir(self.index_dir()).map_or(0, |d| {
                d.flatten()
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum()
            });
        s
    }

    /// Kinds/sources present, for tool descriptions and status output.
    pub fn sources(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .state
            .read()
            .unwrap()
            .meta
            .values()
            .map(|m| m.source.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

/// Mirror an episode as a Recall record (`episode:<id>`).
pub fn record_from_episode(ep: &crate::Episode) -> Record {
    let summary = ep.summary.trim();
    let title = summary.lines().next().unwrap_or("").trim();
    let mut r = Record::new(
        format!("episode:{}", ep.id),
        RecordKind::Episode,
        "episodes",
        ep.created_at,
        if title.is_empty() { "(episode)" } else { title },
        summary,
    );
    r.parent = Some(ep.working_dir.to_string_lossy().into_owned());
    if summary.len() > r.abstract_.len() {
        r.body = Some(summary.to_string());
    }
    r.fingerprint = format!("{:x}", md5_like(summary));
    r
}

/// Mirror a memory-bank page as a Knowledge record (`bank:<slug>`).
pub fn record_from_bank_page(
    slug: &str,
    abstract_: &str,
    modified: DateTime<Utc>,
    fingerprint: &str,
) -> Record {
    let mut r = Record::new(
        format!("bank:{slug}"),
        RecordKind::Knowledge,
        "bank",
        modified,
        slug.replace(['-', '_'], " "),
        abstract_,
    );
    r.fingerprint = fingerprint.to_string();
    r
}

/// Cheap stable content hash (FNV-1a 64) for fingerprints.
pub(crate) fn md5_like(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

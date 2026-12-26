use std::collections::HashMap;
use std::io::{BufReader, Read};

use bincode::Options;
use chrono::DateTime;
use eyre::Result;
use serde::{Deserialize, Serialize};

use crate::hybrid_search::{Bm25Snapshot, HybridIndex};
use crate::record::RecordKind;

use super::{GRAPH_BASENAME, Meta, RecallState, RecallStore, SNAPSHOT_FILE};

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

impl Meta {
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

impl RecallStore {
    pub(super) fn encode_snapshot(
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

    pub(super) fn try_load_snapshot(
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
}

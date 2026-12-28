//! Episode store: persistent storage for episodes using SQLite WAL.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use eyre::{Result, WrapErr};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tracing::{debug, warn};

use crate::episode::{Episode, EpisodeSource};
use crate::hybrid_search::{HybridIndex, HybridScore};
use crate::recall::{RecallStore, record_from_episode};

const EMBEDDING_PROVENANCE_KEY: &str = "embedding_provenance";
const SQLITE_DB_FILENAME: &str = "episodes.db";

/// Thread-safe handle to the SQLite WAL episode store (`episodes.db`).
struct EpisodeSqliteDb {
    conn: StdMutex<Connection>,
}

impl EpisodeSqliteDb {
    fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).wrap_err_with(|| {
            format!("failed to open SQLite episode store at {}", path.display())
        })?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .wrap_err("failed to configure SQLite busy_timeout")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .wrap_err("failed to enable SQLite WAL mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .wrap_err("failed to set SQLite synchronous=NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS episodes (id TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS embeddings (id TEXT PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .wrap_err("failed to initialize SQLite episode tables")?;
        Ok(Self {
            conn: StdMutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Identity of the embedding space stored in `episodes.db`.
///
/// Two models can share the same dimension (e.g. two 1536-dim models) while
/// producing incompatible cosine geometries. Persisting `(provider, model,
/// dimension)` lets the store detect same-dimension switches at boot rather
/// than silently mixing vectors from different spaces.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingSpace {
    pub provider: String,
    pub model: String,
    pub dimension: usize,
}

impl EmbeddingSpace {
    pub fn new(provider: impl Into<String>, model: impl Into<String>, dimension: usize) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            dimension,
        }
    }
}

/// Recorded when an `EpisodeStore` is opened with an active embedding space
/// that disagrees with the provenance persisted in `episodes.redb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingSpaceMismatch {
    pub stored: EmbeddingSpace,
    pub active: EmbeddingSpace,
}

/// Default embedding dimension (OpenAI text-embedding-3-small).
pub const DEFAULT_DIMENSION: usize = 1536;

/// O(1) zero-allocation length check for bincode 1.x `Vec<f32>` blobs
/// (`[len: u64 LE][len × f32]`).
fn bincode_vec_f32_len(bytes: &[u8]) -> Option<usize> {
    let header: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    let len = usize::try_from(u64::from_le_bytes(header)).ok()?;
    len.checked_mul(4)
        .is_some_and(|body| bytes.len() - 8 >= body)
        .then_some(len)
}

fn insert_episode_if_absent(db: &EpisodeSqliteDb, episode: &Episode) -> Result<bool> {
    let episode_json = serde_json::to_string(episode).wrap_err("failed to serialize episode")?;
    let mut conn = db.lock();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM episodes WHERE id = ?1",
            params![episode.id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO episodes (id, json) VALUES (?1, ?2)",
        params![episode.id.as_str(), episode_json.as_str()],
    )?;
    tx.commit()?;
    Ok(true)
}

fn read_episode(db: &EpisodeSqliteDb, episode_id: &str) -> Result<Option<Episode>> {
    let conn = db.lock();
    let json: Option<String> = conn
        .query_row(
            "SELECT json FROM episodes WHERE id = ?1",
            params![episode_id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|j| serde_json::from_str(&j).wrap_err("failed to deserialize stored episode"))
        .transpose()
}

/// The width of the episode's stored embedding: `None` when it has none or
/// one that does not decode.
fn embedding_width(db: &EpisodeSqliteDb, episode_id: &str) -> Result<Option<usize>> {
    let conn = db.lock();
    let bytes: Option<Vec<u8>> = conn
        .query_row(
            "SELECT data FROM embeddings WHERE id = ?1",
            params![episode_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(bytes.and_then(|b| bincode_vec_f32_len(&b)))
}

/// Write `contents` to `path` by atomic rename, so a reader sees the old file
/// or the whole new one.
fn publish(path: &Path, contents: &[u8]) -> Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, contents).wrap_err("failed to write conversation handoff file")?;
    std::fs::rename(&temporary, path).wrap_err("failed to publish conversation handoff file")
}

/// Open and exclusively lock an episode's handoff lock file, creating it.
fn lock_handoff(path: &Path) -> Result<std::fs::File> {
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .wrap_err("failed to open conversation handoff lock")?;
    fs2::FileExt::lock_exclusive(&lock_file).wrap_err("failed to lock conversation handoff")?;
    Ok(lock_file)
}

/// Read a handoff file: `None` when it does not exist. Any other read error
/// fails the handoff closed, without a permit, so the next compaction retries.
fn read_handoff_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err("failed to read conversation handoff file"),
    }
}

/// The done marker's contents: the text the handoff embedded, the vector and
/// the embedder that made it (empty when the profile names none).
#[derive(serde::Serialize, serde::Deserialize)]
struct CompletionRecord {
    summary: String,
    vector: Vec<f32>,
    #[serde(default)]
    embedder: String,
}

/// What a handoff's done marker says.
enum Completion {
    Incomplete,
    Embedded(CompletionRecord),
    Unrecorded,
}

fn read_completion(done: &Path) -> Result<Completion> {
    let Some(raw) = read_handoff_file(done)? else {
        return Ok(Completion::Incomplete);
    };
    Ok(match serde_json::from_slice::<CompletionRecord>(&raw) {
        Ok(record) if !record.vector.is_empty() => Completion::Embedded(record),
        _ => Completion::Unrecorded,
    })
}

/// Held across the durable write AND downstream recall/embedding work for
/// one Conversation episode. The per-episode OS lock is released on drop;
/// [`Self::complete`] is the only operation that creates the durable done
/// marker. Process/task termination before `complete` therefore retries the
/// handoff instead of treating an in-flight claim as success (#1620).
pub struct EpisodeHandoffPermit {
    episode: Episode,
    completed: Option<CompletionRecord>,
    marker_root: PathBuf,
    _lock_file: std::fs::File,
}

impl EpisodeHandoffPermit {
    /// The episode the handoff is for: the one the first claim stored, which
    /// may be an earlier compaction than the caller's. Recall and embedding
    /// must use its text, so every index holds the same body for the id.
    pub fn episode(&self) -> &Episode {
        &self.episode
    }

    /// The vector an earlier handoff already computed for [`Self::episode`],
    /// when a handle that completed it left an index this one has to make
    /// durable. Only a vector `embedder` made at `dimension` is returned: one
    /// from another embedder or of another width (the profile switched
    /// models since) is never reused. Embed when this is `None`.
    pub fn completed_vector(&self, embedder: &str, dimension: usize) -> Option<&[f32]> {
        self.completed
            .as_ref()
            .filter(|r| r.embedder == embedder && r.vector.len() == dimension)
            .map(|r| r.vector.as_slice())
    }

    /// Mark the full handoff (store + recall + embedding) complete, recording
    /// the episode's text, its vector and the `embedder` that made it, so a
    /// canonical handle on the same embedder can later store the vector
    /// without embedding again. The done marker is published by
    /// atomic rename while the per-episode lock is still held, so another
    /// process either sees the old incomplete state or the completed marker,
    /// never a partial one.
    pub fn complete(self, vector: &[f32], embedder: &str) -> Result<()> {
        let done = self.marker_root.join(format!("{}.done", self.episode.id));
        let record = CompletionRecord {
            summary: self.episode.summary.clone(),
            vector: vector.to_vec(),
            embedder: embedder.to_owned(),
        };
        publish(&done, &serde_json::to_vec(&record)?)
    }
}

#[derive(Default)]
struct ProvenanceState {
    active: Option<EmbeddingSpace>,
    mismatch: Option<EmbeddingSpaceMismatch>,
}

/// Persistent store for episodes backed by SQLite WAL (with one-shot migration
/// from legacy `episodes.redb`) and an in-memory hybrid BM25 + HNSW index.
pub struct EpisodeStore {
    db: Arc<EpisodeSqliteDb>,
    index: RwLock<HybridIndex>,
    index_write_gate: Arc<tokio::sync::Mutex<()>>,
    dimension: AtomicUsize,
    provenance: RwLock<ProvenanceState>,
    handoff_marker_root: PathBuf,
    last_data_version: AtomicI64,
}

fn sqlite_data_version(db: &EpisodeSqliteDb) -> Result<i64> {
    Ok(db
        .lock()
        .pragma_query_value(None, "data_version", |row| row.get(0))?)
}

fn read_stored_provenance(conn: &Connection) -> Result<Option<EmbeddingSpace>> {
    Ok(conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![EMBEDDING_PROVENANCE_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| serde_json::from_str::<EmbeddingSpace>(&v).ok()))
}

fn seed_provenance_if_absent(tx: &Transaction<'_>, active: &EmbeddingSpace) -> Result<()> {
    let json = serde_json::to_string(active)?;
    tx.execute(
        "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)",
        params![EMBEDDING_PROVENANCE_KEY, json.as_str()],
    )?;
    Ok(())
}

fn compute_provenance_mismatch(
    active: Option<&EmbeddingSpace>,
    stored: Option<&EmbeddingSpace>,
) -> Option<EmbeddingSpaceMismatch> {
    match (active, stored) {
        (Some(active), Some(stored)) if stored != active => Some(EmbeddingSpaceMismatch {
            stored: stored.clone(),
            active: active.clone(),
        }),
        _ => None,
    }
}

struct HybridIndexSnapshot {
    index: HybridIndex,
    provenance_mismatch: Option<EmbeddingSpaceMismatch>,
    data_version: i64,
}

/// Rebuild the in-memory `HybridIndex` alongside embedding provenance and
/// `PRAGMA data_version` from a single SQLite WAL read transaction so
/// provenance checks and loaded vectors always observe the exact same snapshot.
fn rebuild_hybrid_index_snapshot(
    db: &EpisodeSqliteDb,
    dimension: usize,
    active_provenance: Option<&EmbeddingSpace>,
) -> Result<HybridIndexSnapshot> {
    let mut conn = db.lock();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let stored_provenance = read_stored_provenance(&tx)?;
    let data_version: i64 = tx.pragma_query_value(None, "data_version", |row| row.get(0))?;
    let provenance_mismatch =
        compute_provenance_mismatch(active_provenance, stored_provenance.as_ref());
    let load_embeddings = provenance_mismatch.is_none();

    let mut index = HybridIndex::new(dimension);
    {
        let mut stmt = tx.prepare(
            "SELECT e.id, e.json, emb.data
             FROM episodes e
             LEFT JOIN embeddings emb ON emb.id = e.id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let ep_id: String = row.get(0)?;
            let json: String = row.get(1)?;
            let emb_bytes: Option<Vec<u8>> = row.get(2)?;
            if let Ok(episode) = serde_json::from_str::<Episode>(&json) {
                let embedding: Option<Vec<f32>> = if load_embeddings {
                    emb_bytes.and_then(|bytes| bincode::deserialize(&bytes).ok())
                } else {
                    None
                };
                index.insert(&ep_id, &episode.summary, embedding.as_deref());
            }
        }
    }
    tx.commit()?;
    Ok(HybridIndexSnapshot {
        index,
        provenance_mismatch,
        data_version,
    })
}

impl EpisodeStore {
    /// Open or create an episode store at the given path.
    pub async fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), DEFAULT_DIMENSION, None).await
    }

    /// Like [`Self::open`] but sizes the vector index to `dimension` instead of
    /// [`DEFAULT_DIMENSION`].
    ///
    /// The HNSW index is built at ONE fixed width and
    /// `HybridIndex::insert` drops any vector that does not match it,
    /// degrading that episode to BM25-only. So the index must be sized from the
    /// embedding provider actually in use — 1536 for `text-embedding-3-small`,
    /// but 768 for in-process EmbeddingGemma, which can never reach 1536
    /// (Matryoshka only truncates downward). Callers that have an embedder
    /// should pass `embedder.dimension()`.
    ///
    /// Changing the dimension invalidates previously persisted embeddings:
    /// they stay in SQLite but are skipped on rebuild (with a warning) until
    /// the episodes are re-embedded.
    pub async fn open_with_dimension(data_dir: impl AsRef<Path>, dimension: usize) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), dimension, None).await
    }

    /// Like [`Self::open_with_dimension`] while persisting and checking full
    /// `(provider, model, dimension)` embedding provenance in `episodes.db`.
    pub async fn open_with_provenance(
        data_dir: impl AsRef<Path>,
        provenance: EmbeddingSpace,
    ) -> Result<Self> {
        let dim = provenance.dimension;
        Self::open_inner(data_dir.as_ref(), dim, Some(provenance)).await
    }

    async fn open_inner(
        data_dir: &Path,
        dimension: usize,
        active_provenance: Option<EmbeddingSpace>,
    ) -> Result<Self> {
        let data_dir = data_dir.to_path_buf();
        tokio::fs::create_dir_all(&data_dir)
            .await
            .wrap_err("failed to create data directory")?;
        let db_path = data_dir.join(SQLITE_DB_FILENAME);
        let handoff_marker_root = data_dir.join("conversation-episode-handoff");
        let active_for_open = active_provenance.clone();

        let (db, snapshot) = tokio::task::spawn_blocking(move || -> Result<_> {
            let db = EpisodeSqliteDb::open(&db_path)?;
            if let Some(active) = active_for_open.as_ref() {
                let mut conn = db.lock();
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if read_stored_provenance(&tx)?.is_none() {
                    seed_provenance_if_absent(&tx, active)?;
                }
                tx.commit()?;
            }
            let snapshot = rebuild_hybrid_index_snapshot(&db, dimension, active_for_open.as_ref())?;
            if let Some(mismatch) = snapshot.provenance_mismatch.as_ref() {
                warn!(
                    path = %data_dir.display(),
                    stored_provider = %mismatch.stored.provider,
                    stored_model = %mismatch.stored.model,
                    stored_dimension = mismatch.stored.dimension,
                    active_provider = %mismatch.active.provider,
                    active_model = %mismatch.active.model,
                    active_dimension = mismatch.active.dimension,
                    "episode store embedding provenance mismatch — \
                     skipping persisted vectors (BM25-only until re-embedded)"
                );
            }
            let coverage = snapshot.index.vector_coverage();
            if coverage.has_dimension_mismatch() {
                warn!(
                    path = %data_dir.display(),
                    expected_dimension = coverage.dimension,
                    mismatched = coverage.dimension_mismatches,
                    vectorized = coverage.vectorized,
                    total = coverage.total,
                    "episode store rebuilt with dimension-mismatched embeddings dropped — \
                     those episodes are BM25-only until re-embedded. This happens when the \
                     configured embedding model changed; stored vectors cannot be converted."
                );
            }
            debug!(
                path = %data_dir.display(),
                vectorized = coverage.vectorized,
                total = coverage.total,
                "opened SQLite WAL episode store"
            );
            Ok((db, snapshot))
        })
        .await??;

        Ok(Self {
            db: Arc::new(db),
            index: RwLock::new(snapshot.index),
            index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
            dimension: AtomicUsize::new(dimension),
            provenance: RwLock::new(ProvenanceState {
                active: active_provenance,
                mismatch: snapshot.provenance_mismatch,
            }),
            handoff_marker_root,
            last_data_version: AtomicI64::new(snapshot.data_version),
        })
    }

    fn apply_index_snapshot(&self, snapshot: HybridIndexSnapshot) {
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = snapshot.index;
        let mut prov = self.provenance.write().unwrap_or_else(|e| e.into_inner());
        prov.mismatch = snapshot.provenance_mismatch;
        self.last_data_version
            .store(snapshot.data_version, Ordering::Release);
    }

    fn with_index_write<R>(&self, what: &str, f: impl FnOnce(&mut HybridIndex) -> R) -> Option<R> {
        match self.index.write() {
            Ok(mut idx) => Some(f(&mut idx)),
            Err(e) => {
                warn!("index write lock poisoned, skipping {what}: {e}");
                None
            }
        }
    }

    fn active_provenance(&self) -> Option<EmbeddingSpace> {
        self.provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .clone()
    }

    /// Present when the active embedding model/provider disagreed with the
    /// stored provenance at open time (including same-dimension model switches),
    /// signaling that stored embeddings need reindexing.
    pub fn provenance_mismatch(&self) -> Option<EmbeddingSpaceMismatch> {
        self.provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .mismatch
            .clone()
    }

    /// Clear stale embeddings after a provenance change, persist `active`,
    /// rebuild the BM25-only in-memory index, and clear the mismatch flag.
    pub async fn reset_embedding_provenance(&self, active: EmbeddingSpace) -> Result<()> {
        let db = Arc::clone(&self.db);
        let _gate = self.index_write_gate.lock().await;
        let active_for_db = active.clone();
        let snapshot = tokio::task::spawn_blocking(move || -> Result<HybridIndexSnapshot> {
            {
                let mut conn = db.lock();
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute("DELETE FROM embeddings", [])?;
                let json = serde_json::to_string(&active_for_db)?;
                tx.execute(
                    "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![EMBEDDING_PROVENANCE_KEY, json.as_str()],
                )?;
                tx.commit()?;
            }
            rebuild_hybrid_index_snapshot(&db, active_for_db.dimension, Some(&active_for_db))
        })
        .await??;

        self.dimension.store(active.dimension, Ordering::Release);
        self.provenance
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .active = Some(active);
        self.apply_index_snapshot(snapshot);
        Ok(())
    }

    /// Store an episode.
    pub async fn store(&self, episode: Episode) -> Result<()> {
        let _gate = self.index_write_gate.lock().await;
        let episode_id = episode.id.clone();
        let summary = episode.summary.clone();
        let db = Arc::clone(&self.db);
        let episode_json =
            serde_json::to_string(&episode).wrap_err("failed to serialize episode")?;
        let ep_id_db = episode_id.clone();

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut conn = db.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO episodes (id, json) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET json = excluded.json",
                params![ep_id_db.as_str(), episode_json.as_str()],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await??;

        self.with_index_write("update", |idx| idx.insert(&episode_id, &summary, None));
        Ok(())
    }

    /// Insert an episode and return a permit only when this caller must run
    /// recall/embedding work. Canonical and degraded handles serialize on a
    /// per-episode OS lock; the durable done marker is written by
    /// `EpisodeHandoffPermit::complete` only after all downstream work has
    /// succeeded. A crash before completion releases the lock and leaves the
    /// next handle free to retry (#1620).
    ///
    /// The first claim wins: a retry from a later compaction, or a canonical
    /// handle arriving after a degraded one, gets a permit for the episode
    /// first claimed, not for `episode`, so the stored body, recall and the
    /// vector all describe one text. A canonical handle that finds the
    /// handoff completed by a degraded one, whose recall and vector were
    /// never durable, still gets a permit, carrying the recorded vector when
    /// it was embedded from that text; otherwise it embeds again. So does a
    /// handle whose canonical `recall` lacks the episode's record or vector,
    /// even when the episode store is complete. Read errors on the marker
    /// files return an error and no permit.
    pub async fn store_if_absent(
        &self,
        episode: Episode,
        recall: Option<Arc<RecallStore>>,
    ) -> Result<Option<EpisodeHandoffPermit>> {
        let _gate = self.index_write_gate.lock().await;
        let marker_root = self.handoff_marker_root.clone();
        let db = Arc::clone(&self.db);
        let expected_width = self
            .index
            .read()
            .map(|idx| idx.vector_coverage().dimension)
            .unwrap_or(DEFAULT_DIMENSION);
        let (permit, indexed) = tokio::task::spawn_blocking(
            move || -> Result<(Option<EpisodeHandoffPermit>, Option<Episode>)> {
                std::fs::create_dir_all(&marker_root)
                    .wrap_err("failed to create conversation handoff marker directory")?;
                let episode_id = episode.id.clone();
                let lock_file = lock_handoff(&marker_root.join(format!("{episode_id}.lock")))?;
                let claim = marker_root.join(format!("{episode_id}.claim.json"));
                let claimed = read_handoff_file(&claim)?
                    .and_then(|raw| serde_json::from_slice::<Episode>(&raw).ok());
                let claimed_summary = claimed.as_ref().map(|c| c.summary.clone());
                let stored = read_episode(&db, &episode_id)?;
                let winner = stored.or(claimed).unwrap_or(episode);
                if claimed_summary.as_deref() != Some(winner.summary.as_str()) {
                    publish(&claim, &serde_json::to_vec(&winner)?)?;
                }
                let inserted = insert_episode_if_absent(&db, &winner)?;
                let indexed = inserted.then(|| winner.clone());
                let store_pending = embedding_width(&db, &episode_id)? != Some(expected_width);
                let recall_pending = match recall.as_ref().filter(|r| !r.is_degraded()) {
                    Some(recall) => recall.needs_vectors(&[record_from_episode(&winner)])?[0],
                    None => false,
                };
                let completed =
                    match read_completion(&marker_root.join(format!("{episode_id}.done")))? {
                        Completion::Incomplete => None,
                        _ if !store_pending && !recall_pending => return Ok((None, indexed)),
                        Completion::Embedded(rec) if rec.summary == winner.summary => Some(rec),
                        Completion::Embedded(_) | Completion::Unrecorded => None,
                    };
                let permit = EpisodeHandoffPermit {
                    episode: winner.clone(),
                    completed,
                    marker_root,
                    _lock_file: lock_file,
                };
                Ok((Some(permit), Some(winner)))
            },
        )
        .await??;

        if let Some(ep) = indexed {
            self.with_index_write("update", |idx| idx.insert(&ep.id, &ep.summary, None));
        }
        Ok(permit)
    }

    /// How much of the episodic index is reachable by vector search.
    ///
    /// Surfaces the one failure mode that is invisible at query time: when the
    /// configured embedding model's width disagrees with the index, those
    /// vectors are dropped and the episodes fall back to BM25-only recall.
    /// Search does not report this — it just gets worse — so a health check
    /// should read it. `dimension_mismatches > 0` means re-embedding is needed;
    /// stored vectors cannot be converted to a different width.
    ///
    /// A degraded (lock-contended) handle reports an empty index.
    pub fn vector_coverage(&self) -> crate::VectorCoverage {
        match self.index.read() {
            Ok(index) => index.vector_coverage(),
            Err(e) => {
                warn!("index read lock poisoned, reporting empty coverage: {e}");
                crate::VectorCoverage {
                    total: 0,
                    vectorized: 0,
                    dimension_mismatches: 0,
                    dimension: 0,
                }
            }
        }
    }

    /// Episodes that carry no usable vector, as `(episode_id, summary)` ready
    /// to re-embed.
    ///
    /// "Usable" means a persisted embedding whose width matches this store's
    /// index. An episode qualifies when its vector is ABSENT (saved while no
    /// embedder was configured, or the embed call failed) or MISMATCHED (the
    /// embedding model changed — stored vectors cannot be converted to a
    /// different width, only regenerated).
    ///
    /// This is the input to `octos memory reindex`. It reads persisted state
    /// rather than the in-memory index, so it stays correct regardless of what
    /// the index dropped at rebuild, and the summary it returns is the exact
    /// text the save path embeds.
    ///
    /// A degraded (lock-contended) handle has no database and returns empty.
    pub async fn episodes_needing_vectors(&self) -> Result<Vec<(String, String)>> {
        let db = Arc::clone(&self.db);
        let expected = self
            .index
            .read()
            .map(|idx| idx.vector_coverage().dimension)
            .unwrap_or(DEFAULT_DIMENSION);

        tokio::task::spawn_blocking(move || {
            let conn = db.lock();
            let mut stmt = conn.prepare(
                "SELECT e.id, e.json, emb.data
                 FROM episodes e
                 LEFT JOIN embeddings emb ON emb.id = e.id",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let ep_id: String = row.get(0)?;
                let json: String = row.get(1)?;
                let emb_bytes: Option<Vec<u8>> = row.get(2)?;
                let Ok(episode) = serde_json::from_str::<Episode>(&json) else {
                    continue;
                };
                if episode.summary.trim().is_empty() {
                    continue;
                }
                if emb_bytes.as_deref().and_then(bincode_vec_f32_len) != Some(expected) {
                    out.push((ep_id, episode.summary));
                }
            }
            Ok(out)
        })
        .await?
    }

    pub async fn store_embedding(&self, episode_id: &str, embedding: Vec<f32>) -> Result<()> {
        let _gate = self.index_write_gate.lock().await;
        let db = Arc::clone(&self.db);
        let ep_id = episode_id.to_string();
        let embedding_len = embedding.len();
        let emb_bytes = bincode::serialize(&embedding).wrap_err("failed to serialize embedding")?;
        let active_provenance = self.active_provenance();
        let dim = self.dimension.load(Ordering::Acquire);

        enum WriteOutcome {
            Written,
            ProvenanceMismatch {
                mismatch: EmbeddingSpaceMismatch,
                snapshot: Box<HybridIndexSnapshot>,
            },
            DimensionMismatch {
                expected: usize,
                actual: usize,
            },
        }

        let outcome = tokio::task::spawn_blocking(move || -> Result<WriteOutcome> {
            let mismatch_found = {
                let mut conn = db.lock();
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let stored = read_stored_provenance(&tx)?;
                if let Some(mismatch) =
                    compute_provenance_mismatch(active_provenance.as_ref(), stored.as_ref())
                {
                    Some(mismatch)
                } else {
                    let expected_dim = active_provenance
                        .as_ref()
                        .or(stored.as_ref())
                        .map(|p| p.dimension);
                    if let Some(expected) = expected_dim
                        && embedding_len != expected
                    {
                        return Ok(WriteOutcome::DimensionMismatch {
                            expected,
                            actual: embedding_len,
                        });
                    }
                    if stored.is_none()
                        && let Some(active) = active_provenance.as_ref()
                    {
                        seed_provenance_if_absent(&tx, active)?;
                    }
                    tx.execute(
                        "INSERT INTO embeddings (id, data) VALUES (?1, ?2)
                         ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                        params![ep_id.as_str(), emb_bytes.as_slice()],
                    )?;
                    tx.commit()?;
                    None
                }
            };
            if let Some(mismatch) = mismatch_found {
                let snapshot = rebuild_hybrid_index_snapshot(&db, dim, active_provenance.as_ref())?;
                return Ok(WriteOutcome::ProvenanceMismatch {
                    mismatch,
                    snapshot: Box::new(snapshot),
                });
            }
            Ok(WriteOutcome::Written)
        })
        .await??;

        match outcome {
            WriteOutcome::Written => {
                self.with_index_write("embedding update", |idx| {
                    idx.add_embedding(episode_id, &embedding);
                });
                Ok(())
            }
            WriteOutcome::ProvenanceMismatch { mismatch, snapshot } => {
                self.apply_index_snapshot(*snapshot);
                eyre::bail!(
                    "refusing to store embedding for '{episode_id}': embedding provenance mismatch \
                     (stored={}/{}:{}, active={}/{}:{})",
                    mismatch.stored.provider,
                    mismatch.stored.model,
                    mismatch.stored.dimension,
                    mismatch.active.provider,
                    mismatch.active.model,
                    mismatch.active.dimension,
                );
            }
            WriteOutcome::DimensionMismatch { expected, actual } => {
                eyre::bail!(
                    "refusing to store embedding for '{episode_id}': dimension mismatch \
                     (expected {expected}, got {actual})"
                );
            }
        }
    }

    /// Refresh the in-memory `HybridIndex` when another SQLite WAL connection
    /// (e.g. a sibling `octos gateway` or `octos serve` process) has committed
    /// changes to `episodes.db` since this handle last built or synced its
    /// index. Uses SQLite's O(1) `PRAGMA data_version` so local-only queries
    /// incur zero rebuilds.
    async fn sync_index_if_external_writes(&self) -> Result<()> {
        let db = Arc::clone(&self.db);
        let observed = self.last_data_version.load(Ordering::Acquire);
        let db_check = Arc::clone(&db);
        let current = tokio::task::spawn_blocking(move || sqlite_data_version(&db_check))
            .await
            .wrap_err("join data_version check")??;
        if current == observed {
            return Ok(());
        }
        let _gate = self.index_write_gate.lock().await;
        if current == self.last_data_version.load(Ordering::Acquire) {
            return Ok(());
        }
        let dimension = self.dimension.load(Ordering::Acquire);
        let active_provenance = self.active_provenance();
        let had_mismatch = self.provenance_mismatch().is_some();
        let snapshot = tokio::task::spawn_blocking(move || {
            rebuild_hybrid_index_snapshot(&db, dimension, active_provenance.as_ref())
        })
        .await
        .wrap_err("join hybrid index external sync")??;
        if !had_mismatch && let Some(mismatch) = snapshot.provenance_mismatch.as_ref() {
            warn!(
                stored_provider = %mismatch.stored.provider,
                stored_model = %mismatch.stored.model,
                stored_dimension = mismatch.stored.dimension,
                active_provider = %mismatch.active.provider,
                active_model = %mismatch.active.model,
                active_dimension = mismatch.active.dimension,
                "detected external embedding provenance change on WAL refresh — \
                 switching in-memory index to BM25-only"
            );
        }
        self.apply_index_snapshot(snapshot);
        Ok(())
    }

    /// Hybrid search across all episodes returning `(Episode, HybridScore)`
    /// pairs, applying an optional `min_best_modality` floor before truncation
    /// and optionally excluding `EpisodeSource::Conversation` entries.
    pub async fn find_relevant_hybrid_scored_filtered(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
        min_best_modality: Option<f32>,
        exclude_conversation: bool,
    ) -> Result<Vec<(Episode, HybridScore)>> {
        self.sync_index_if_external_writes().await?;
        const FILTER_OVERFETCH: usize = 8;
        let search_limit = if exclude_conversation {
            limit.saturating_mul(FILTER_OVERFETCH).max(limit)
        } else {
            limit
        };
        let id_scores = {
            let idx = self
                .index
                .read()
                .map_err(|e| eyre::eyre!("index lock poisoned: {e}"))?;
            idx.search_scored_filtered(
                query,
                query_embedding.as_deref(),
                search_limit,
                min_best_modality,
            )
        };
        if id_scores.is_empty() {
            return Ok(Vec::new());
        }
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || {
            let conn = db.lock();
            let mut stmt = conn.prepare("SELECT json FROM episodes WHERE id = ?1")?;
            let mut scored = Vec::with_capacity(limit.min(id_scores.len()));
            for (id, score) in id_scores {
                if scored.len() >= limit {
                    break;
                }
                if let Some(json) = stmt
                    .query_row(params![id.as_str()], |row| row.get::<_, String>(0))
                    .optional()?
                    && let Ok(episode) = serde_json::from_str::<Episode>(&json)
                    && (!exclude_conversation || episode.source != EpisodeSource::Conversation)
                {
                    scored.push((episode, score));
                }
            }
            Ok(scored)
        })
        .await?
    }
}

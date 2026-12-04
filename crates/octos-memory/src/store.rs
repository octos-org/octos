//! Episode store: persistent storage for episodes using redb (pure Rust).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use eyre::{Result, WrapErr};
use redb::{Database, ReadableTable, TableDefinition};
use tracing::{debug, warn};

use crate::episode::{Episode, EpisodeSource};
use crate::hybrid_search::{HybridIndex, HybridScore};
use crate::recall::{RecallStore, record_from_episode};

/// Table for episodes: key = episode_id, value = JSON
const EPISODES_TABLE: TableDefinition<&str, &str> = TableDefinition::new("episodes");

/// Index table for episodes by working directory: key = cwd, value = list of episode IDs (JSON)
const CWD_INDEX_TABLE: TableDefinition<&str, &str> = TableDefinition::new("cwd_index");

/// Table for episode embeddings: key = episode_id, value = bincode-serialized Vec<f32>
const EMBEDDINGS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("embeddings");

/// Table for store-level metadata (embedding provenance, etc.): key = meta key, value = JSON
const METADATA_TABLE: TableDefinition<&str, &str> = TableDefinition::new("metadata");
const EMBEDDING_PROVENANCE_KEY: &str = "embedding_provenance";

/// Identity of the embedding space stored in `episodes.redb`.
///
/// Two models can share the same dimension (e.g. two 1536-dim models) while
/// producing incompatible cosine geometries. Persisting `(provider, model,
/// dimension)` lets the store detect same-dimension switches at boot rather
/// than silently mixing vectors from different spaces.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingProvenance {
    pub provider: String,
    pub model: String,
    pub dimension: usize,
}

impl EmbeddingProvenance {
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
pub struct EmbeddingProvenanceMismatch {
    pub stored: EmbeddingProvenance,
    pub active: EmbeddingProvenance,
}

/// Default embedding dimension (OpenAI text-embedding-3-small), used when the
/// caller opens the store without declaring a width.
///
/// Public because remote OpenAI-compatible providers whose native size differs
/// (e.g. DashScope `text-embedding-v4` at 1024) can be pinned to this value via
/// the `dimensions` request field. Providers that CANNOT reach it — notably
/// in-process EmbeddingGemma at 768, since Matryoshka only truncates downward —
/// must instead size the index itself via [`EpisodeStore::open_with_dimension`].
pub const DEFAULT_DIMENSION: usize = 1536;

/// Typed cause for "the redb episode store at `path` is already owned by
/// another process".
///
/// redb is single-writer-single-process, so a second `octos serve` against the
/// same data dir can never open it. That is a deployment/config mistake with a
/// concrete fix, not an internal fault — but the strict opener used to report
/// it as an untyped string, so every caller upstack could only re-wrap prose.
/// Carrying a typed cause lets a caller *recognise* the condition
/// ([`is_episode_store_locked`]) and render its own actionable message, the
/// same way the API layer already downcasts to [`std::io::Error`] for
/// permission-denied workspaces.
#[derive(Debug, Clone)]
pub struct EpisodeStoreLocked {
    /// The `episodes.redb` path whose lock is held elsewhere.
    pub path: PathBuf,
}

impl std::fmt::Display for EpisodeStoreLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Keep the redb wording ("Database already open. Cannot acquire
        // lock.") — operators grep for it and it is what redb itself prints.
        write!(
            f,
            "failed to open redb database at {}: Database already open. \
             Cannot acquire lock. Another octos process (typically an `octos \
             serve` daemon) already owns this data directory. Stop it, or \
             start this instance against its own storage with \
             `--instance-data-dir <dir>`.",
            self.path.display(),
        )
    }
}

impl std::error::Error for EpisodeStoreLocked {}

/// True when `error` carries an [`EpisodeStoreLocked`] anywhere in its eyre
/// chain — i.e. the failure is redb lock contention rather than corruption,
/// I/O, or a permission problem.
///
/// Structural (downcast), not string matching, so wrapping the error with
/// extra context upstack cannot break the check.
pub fn is_episode_store_locked(error: &eyre::Report) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<EpisodeStoreLocked>().is_some())
}

/// Parse a cwd-index JSON array of episode IDs. On corrupt JSON, salvage any
/// quoted strings that look like episode IDs instead of silently replacing
/// the list with an empty one (which would orphan every other episode
/// indexed under that cwd). Shared by the store, scan, and delete paths so
/// corruption handling stays consistent.
fn parse_episode_ids_with_salvage(raw: &str) -> Vec<String> {
    match serde_json::from_str(raw) {
        Ok(ids) => ids,
        Err(e) => {
            warn!(
                "failed to parse cwd index JSON ({} bytes): {e}; attempting salvage",
                raw.len()
            );
            let salvaged: Vec<String> = raw
                .split('"')
                .enumerate()
                .filter_map(|(i, s)| {
                    // Odd indices are inside quotes in valid JSON arrays
                    if i % 2 == 1 && !s.is_empty() && !s.contains(['[', ']', ',']) {
                        Some(s.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            warn!(
                "salvaged {} episode IDs from corrupted index",
                salvaged.len()
            );
            salvaged
        }
    }
}

/// Store for episodes using redb (pure Rust embedded database).
///
/// # Degraded mode
///
/// `redb` is a single-writer-single-process embedded database — only
/// one process at a time may hold the OS file lock on
/// `episodes.redb`. In the production fleet `octos serve` and
/// `octos gateway` run as separate processes that bootstrap
/// `ProfileRuntime` independently per profile, and both call
/// `EpisodeStore::open` against the same path. The first opener (the
/// long-lived `octos serve` daemon) wins; the second opener (`octos
/// gateway` subprocesses) previously crashed with
/// `redb::DatabaseError::DatabaseAlreadyOpen` ("Database already
/// open. Cannot acquire lock."), launchd restarted it, and the cycle
/// repeated every ~2 seconds.
///
/// To prevent that crashloop without sacrificing serve-mode
/// persistence, [`EpisodeStore::open_or_degraded`] falls back to a
/// **degraded** in-memory store when the redb file is already locked:
/// `db` is `None`, all mutating operations silently no-op, and all
/// public read operations return empty. Callers that need to observe
/// the degradation (logging, metrics) can read [`Self::is_degraded`].
///
/// Two opener entry points formalize the role split:
/// - [`Self::open`] (strict) — fails when the lock is already held.
///   The right choice for the process that *must* own the canonical
///   store (`octos serve`, `octos chat`, the test suite). Surfaces
///   deployment misconfigurations as errors instead of silently
///   degrading the canonical writer.
/// - [`Self::open_or_degraded`] — falls back to the degraded handle
///   on lock contention. The right choice for `octos gateway`
///   subprocesses (and other companion processes) that should keep
///   going when the canonical store is owned elsewhere.
///
/// This split prevents the gateway-starts-first dev workflow from
/// flipping canonical ownership to gateway and degrading serve.
///
/// Episode reads on the gateway path are best-effort already
/// (memory-bank recall happens through the in-process `MemoryStore`,
/// not `EpisodeStore`), and episode writes from a sub-agent are
/// completion-summary persistence that serve will redo on
/// `/api/chat` if it cares. The fleet still benefits from gateway
/// channel polling staying alive.
fn insert_episode_if_absent(db: &Database, episode: &Episode) -> Result<bool> {
    let episode_id = episode.id.clone();
    let cwd = episode.working_dir.to_string_lossy().to_string();
    let episode_json = serde_json::to_string(episode).wrap_err("failed to serialize episode")?;
    let write_txn = db.begin_write()?;
    let inserted = {
        let mut table = write_txn.open_table(EPISODES_TABLE)?;
        if table.get(episode_id.as_str())?.is_some() {
            false
        } else {
            table.insert(episode_id.as_str(), episode_json.as_str())?;
            let mut index = write_txn.open_table(CWD_INDEX_TABLE)?;
            let existing: Vec<String> = index
                .get(cwd.as_str())?
                .map(|v| parse_episode_ids_with_salvage(v.value()))
                .unwrap_or_default();
            if !existing.contains(&episode_id) {
                let mut ids = existing;
                ids.push(episode_id);
                index.insert(cwd.as_str(), serde_json::to_string(&ids)?.as_str())?;
            }
            true
        }
    };
    if inserted {
        write_txn.commit()?;
    }
    Ok(inserted)
}

fn read_episode(db: &Database, episode_id: &str) -> Result<Option<Episode>> {
    let read_txn = db.begin_read()?;
    let table = read_txn.open_table(EPISODES_TABLE)?;
    let Some(json) = table.get(episode_id)? else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_str(json.value()).wrap_err("failed to deserialize stored episode")?,
    ))
}

/// The width of the episode's stored embedding: `None` when it has none or
/// one that does not decode.
fn embedding_width(db: &Database, episode_id: &str) -> Result<Option<usize>> {
    let read_txn = db.begin_read()?;
    let table = read_txn.open_table(EMBEDDINGS_TABLE)?;
    let width = table.get(episode_id)?.and_then(|bytes| {
        bincode::deserialize::<Vec<f32>>(bytes.value())
            .ok()
            .map(|vector| vector.len())
    });
    Ok(width)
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
    /// No marker: never completed, or an attempt died before completing.
    Incomplete,
    /// Completed, recording the vector embedded from its summary.
    Embedded(CompletionRecord),
    /// Completed, but the marker holds no usable vector: the bare marker of
    /// an earlier build, or an empty or corrupt one. A canonical handle that
    /// still lacks the vector embeds again; it never skips the backfill.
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
    marker_root: Option<PathBuf>,
    _lock_file: Option<std::fs::File>,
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
            .filter(|record| record.embedder == embedder && record.vector.len() == dimension)
            .map(|record| record.vector.as_slice())
    }

    /// Mark the full handoff (store + recall + embedding) complete, recording
    /// the episode's text, its vector and the `embedder` that made it, so a
    /// canonical handle on the same embedder can later store the vector
    /// without embedding again. The done marker is published by
    /// atomic rename while the per-episode lock is still held, so another
    /// process either sees the old incomplete state or the completed marker,
    /// never a partial one.
    pub fn complete(self, vector: &[f32], embedder: &str) -> Result<()> {
        let Some(root) = self.marker_root.as_ref() else {
            return Ok(());
        };
        let done = root.join(format!("{}.done", self.episode.id));
        let record = CompletionRecord {
            summary: self.episode.summary.clone(),
            vector: vector.to_vec(),
            embedder: embedder.to_owned(),
        };
        publish(&done, &serde_json::to_vec(&record)?)
    }
}

pub struct EpisodeStore {
    /// `Some(db)` when the redb file was successfully opened (the
    /// owning process). `None` when this is a degraded in-memory
    /// fallback because the redb file lock was already held by
    /// another process (see the type-level docs).
    db: Option<Arc<Database>>,
    index: RwLock<HybridIndex>,
    /// Serializes redb+index mutations (`store`, `store_if_absent`,
    /// `store_embedding`, `delete_by_id`) with full-index rebuilds
    /// (`compact_index`, `reset_embedding_provenance`) so a rebuild can never
    /// swap an older snapshot over a newer write.
    index_write_gate: Arc<tokio::sync::Mutex<()>>,
    dimension: usize,
    /// Persisted embedding provenance loaded from `episodes.redb`.
    stored_provenance: RwLock<Option<EmbeddingProvenance>>,
    /// Set when the store was opened with an active embedding model/provider
    /// that disagrees with the persisted provenance (including same-dimension
    /// model switches), flagging that stored embeddings must be re-embedded.
    provenance_mismatch: RwLock<Option<EmbeddingProvenanceMismatch>>,
    /// Per-episode OS locks and durable completion markers used by
    /// `store_if_absent`. Unlike the locked redb, these files are shared by
    /// canonical and degraded processes and make crash/restart handoffs
    /// retryable without duplicate recall/embed work (#1620).
    handoff_marker_root: Option<PathBuf>,
}

fn rebuild_hybrid_index_from_db(
    db: &Database,
    dimension: usize,
    load_embeddings: bool,
) -> Result<HybridIndex> {
    let mut index = HybridIndex::new(dimension);
    let read_txn = db.begin_read()?;
    let episodes_table = read_txn.open_table(EPISODES_TABLE)?;
    let embeddings_table = read_txn.open_table(EMBEDDINGS_TABLE)?;

    for entry in episodes_table.iter()? {
        let (key, value) = entry?;
        let ep_id = key.value().to_string();
        if let Ok(episode) = serde_json::from_str::<Episode>(value.value()) {
            let embedding: Option<Vec<f32>> = if load_embeddings {
                embeddings_table
                    .get(ep_id.as_str())
                    .ok()
                    .flatten()
                    .and_then(|v| bincode::deserialize(v.value()).ok())
            } else {
                None
            };
            index.insert(&ep_id, &episode.summary, embedding.as_deref());
        }
    }
    Ok(index)
}

impl EpisodeStore {
    /// Create an isolated store whose database never touches the filesystem.
    ///
    /// Hosts use this when all persistent state belongs to their own broker.
    /// Unlike degraded mode, this is a functional database with normal reads
    /// and writes, discarded when the last handle is dropped.
    pub fn in_memory() -> Result<Self> {
        let db = Database::builder().create_with_backend(redb::backends::InMemoryBackend::new())?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(EPISODES_TABLE)?;
            let _ = write_txn.open_table(CWD_INDEX_TABLE)?;
            let _ = write_txn.open_table(EMBEDDINGS_TABLE)?;
            let _ = write_txn.open_table(METADATA_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self {
            db: Some(Arc::new(db)),
            index: RwLock::new(HybridIndex::new(DEFAULT_DIMENSION)),
            index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
            dimension: DEFAULT_DIMENSION,
            stored_provenance: RwLock::new(None),
            provenance_mismatch: RwLock::new(None),
            handoff_marker_root: None,
        })
    }

    /// Open or create an episode store at the given path.
    ///
    /// **Strict mode** — fails if the redb file lock is already held
    /// by another process. This is the right entry point for the
    /// process that *must* own the canonical store (`octos serve`,
    /// `octos chat`, the agent test suite). If the lock is held, the
    /// caller likely has a deployment misconfiguration and should
    /// surface the error rather than silently degrading.
    ///
    /// For the `octos gateway` subprocess (and anywhere else that
    /// runs alongside an existing serve daemon and should keep going
    /// when the canonical store is owned elsewhere), use
    /// [`Self::open_or_degraded`].
    pub async fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), false, DEFAULT_DIMENSION, None).await
    }

    /// Like [`Self::open`] but sizes the vector index to `dimension` instead of
    /// [`DEFAULT_DIMENSION`].
    ///
    /// The HNSW index is built at ONE fixed width and
    /// [`HybridIndex::insert`] drops any vector that does not match it,
    /// degrading that episode to BM25-only. So the index must be sized from the
    /// embedding provider actually in use — 1536 for `text-embedding-3-small`,
    /// but 768 for in-process EmbeddingGemma, which can never reach 1536
    /// (Matryoshka only truncates downward). Callers that have an embedder
    /// should pass `embedder.dimension()`.
    ///
    /// Changing the dimension invalidates previously persisted embeddings:
    /// they stay in redb but are skipped on rebuild (with a warning) until
    /// the episodes are re-embedded.
    pub async fn open_with_dimension(data_dir: impl AsRef<Path>, dimension: usize) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), false, dimension, None).await
    }

    /// Like [`Self::open_with_dimension`] while persisting and checking full
    /// `(provider, model, dimension)` embedding provenance in `episodes.redb`.
    pub async fn open_with_provenance(
        data_dir: impl AsRef<Path>,
        provenance: EmbeddingProvenance,
    ) -> Result<Self> {
        let dim = provenance.dimension;
        Self::open_inner(data_dir.as_ref(), false, dim, Some(provenance)).await
    }

    /// Open or create an episode store at the given path, falling
    /// back to a degraded in-memory store when the redb file lock is
    /// already held by another process.
    ///
    /// This is the right entry point for the `octos gateway`
    /// subprocess: `octos serve` always wins the lock in production
    /// (process_manager spawns gateway after `ProfileRuntime` has
    /// already bootstrapped every profile), so gateway always gets a
    /// degraded handle when serve is the parent daemon. Writes on a
    /// degraded handle silently no-op; reads return empty. See the
    /// type-level docs on [`EpisodeStore`].
    ///
    /// **Other failure modes still bubble up.** Only the typed
    /// `redb::DatabaseError::DatabaseAlreadyOpen` triggers the
    /// degraded fallback; corruption / I/O / permission errors are
    /// returned as `Err`.
    pub async fn open_or_degraded(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), true, DEFAULT_DIMENSION, None).await
    }

    /// [`Self::open_or_degraded`] with an explicit vector-index width.
    /// See [`Self::open_with_dimension`] for why this must track the embedder.
    pub async fn open_or_degraded_with_dimension(
        data_dir: impl AsRef<Path>,
        dimension: usize,
    ) -> Result<Self> {
        Self::open_inner(data_dir.as_ref(), true, dimension, None).await
    }

    /// [`Self::open_or_degraded`] with persisted embedding provenance checking.
    pub async fn open_or_degraded_with_provenance(
        data_dir: impl AsRef<Path>,
        provenance: EmbeddingProvenance,
    ) -> Result<Self> {
        let dim = provenance.dimension;
        Self::open_inner(data_dir.as_ref(), true, dim, Some(provenance)).await
    }

    async fn open_inner(
        data_dir: &Path,
        allow_degraded: bool,
        dimension: usize,
        active_provenance: Option<EmbeddingProvenance>,
    ) -> Result<Self> {
        let data_dir = data_dir.to_path_buf();
        tokio::fs::create_dir_all(&data_dir)
            .await
            .wrap_err("failed to create data directory")?;

        let db_path = data_dir.join("episodes.redb");
        let db_path_for_log = db_path.clone();
        let handoff_marker_root = data_dir.join("conversation-episode-handoff");

        type OpenBundle = (
            Database,
            HybridIndex,
            Option<EmbeddingProvenance>,
            Option<EmbeddingProvenanceMismatch>,
        );

        // redb is sync, so we spawn_blocking for the initial open + table init + index rebuild.
        //
        // We surface the `DatabaseAlreadyOpen` case as a typed sentinel
        // (`Ok(None)`) so the outer task can decide whether to install
        // the degraded fallback (gateway) or propagate the error
        // (serve). Every other error bubbles up verbatim.
        let result: Result<Option<OpenBundle>> = tokio::task::spawn_blocking(move || {
            let db = match Database::create(&db_path) {
                Ok(db) => db,
                Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Ok(None),
                Err(e) => {
                    return Err(eyre::Report::new(e).wrap_err("failed to open redb database"));
                }
            };

            // Initialize tables
            let write_txn = db.begin_write()?;
            {
                let _ = write_txn.open_table(EPISODES_TABLE)?;
                let _ = write_txn.open_table(CWD_INDEX_TABLE)?;
                let _ = write_txn.open_table(EMBEDDINGS_TABLE)?;
                let _ = write_txn.open_table(METADATA_TABLE)?;
            }
            write_txn.commit()?;

            // Read persisted embedding provenance (if any) and detect mismatch
            // against the active embedder, including same-dimension model changes.
            let mut stored_provenance: Option<EmbeddingProvenance> = {
                let read_txn = db.begin_read()?;
                let meta_table = read_txn.open_table(METADATA_TABLE)?;
                meta_table
                    .get(EMBEDDING_PROVENANCE_KEY)?
                    .and_then(|v| serde_json::from_str::<EmbeddingProvenance>(v.value()).ok())
            };
            let mut provenance_mismatch: Option<EmbeddingProvenanceMismatch> = None;
            if let Some(active) = active_provenance {
                match &stored_provenance {
                    Some(stored) if *stored != active => {
                        warn!(
                            path = %data_dir.display(),
                            stored_provider = %stored.provider,
                            stored_model = %stored.model,
                            stored_dimension = stored.dimension,
                            active_provider = %active.provider,
                            active_model = %active.model,
                            active_dimension = active.dimension,
                            "episode store embedding provenance mismatch — \
                             skipping persisted vectors (BM25-only until re-embedded)"
                        );
                        provenance_mismatch = Some(EmbeddingProvenanceMismatch {
                            stored: stored.clone(),
                            active,
                        });
                    }
                    Some(_) => {}
                    None => {
                        let write_txn = db.begin_write()?;
                        {
                            let mut meta_table = write_txn.open_table(METADATA_TABLE)?;
                            let json = serde_json::to_string(&active)?;
                            meta_table.insert(EMBEDDING_PROVENANCE_KEY, json.as_str())?;
                        }
                        write_txn.commit()?;
                        stored_provenance = Some(active);
                    }
                }
            }

            // Rebuild in-memory hybrid index from stored data; skip persisted
            // vectors when provenance disagrees so incompatible vector spaces
            // are never silently mixed.
            let load_embeddings = provenance_mismatch.is_none();
            let index = rebuild_hybrid_index_from_db(&db, dimension, load_embeddings)?;

            // One summary instead of one line per episode. `insert` warns on
            // the first mismatch and counts the rest, so without this a
            // model change was either a single warning buried in the boot
            // log or (before) thousands of identical ones.
            let coverage = index.vector_coverage();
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
                "opened episode store"
            );
            Ok(Some((db, index, stored_provenance, provenance_mismatch)))
        })
        .await?;

        match result? {
            Some((db, index, stored_provenance, provenance_mismatch)) => Ok(Self {
                db: Some(Arc::new(db)),
                index: RwLock::new(index),
                index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
                dimension,
                stored_provenance: RwLock::new(stored_provenance),
                provenance_mismatch: RwLock::new(provenance_mismatch),
                handoff_marker_root: Some(handoff_marker_root.clone()),
            }),
            None if allow_degraded => {
                warn!(
                    path = %db_path_for_log.display(),
                    "redb episode store already held by another process; \
                     installing degraded in-memory fallback. Writes will \
                     no-op and reads will return empty for this handle. \
                     This is expected for `octos gateway` subprocesses \
                     when `octos serve` already owns the lock."
                );
                Ok(Self {
                    db: None,
                    index: RwLock::new(HybridIndex::new(dimension)),
                    index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
                    dimension,
                    stored_provenance: RwLock::new(None),
                    provenance_mismatch: RwLock::new(None),
                    handoff_marker_root: Some(handoff_marker_root),
                })
            }
            // Typed and UNWRAPPED, so callers upstack can both recognise the
            // condition (`is_episode_store_locked`) and forward a message
            // that already names the path and the remedy. The
            // developer-facing "wrong opener?" hint is a log line rather than
            // error context: it is noise for the operator who sees this on a
            // session/open, and burying the actionable sentence one level
            // deeper is exactly what made this error unreadable in clients.
            None => {
                debug!(
                    path = %db_path_for_log.display(),
                    "strict `EpisodeStore::open` failed on a held lock — if this is the \
                     `octos gateway` subprocess, call `open_or_degraded` instead"
                );
                Err(eyre::Report::new(EpisodeStoreLocked {
                    path: db_path_for_log.clone(),
                }))
            }
        }
    }

    /// `true` when this store is operating in the degraded in-memory
    /// fallback mode described on the type-level docs (the redb file
    /// lock was already held when [`Self::open_or_degraded`] ran).
    /// Callers can use this for diagnostics, metrics, or to skip
    /// persistence-dependent codepaths.
    pub fn is_degraded(&self) -> bool {
        self.db.is_none()
    }

    /// Persisted embedding provenance stored in `episodes.redb`, if recorded.
    pub fn stored_embedding_provenance(&self) -> Option<EmbeddingProvenance> {
        self.stored_provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Present when the active embedding model/provider disagreed with the
    /// stored provenance at open time (including same-dimension model switches),
    /// signaling that stored embeddings need reindexing.
    pub fn provenance_mismatch(&self) -> Option<EmbeddingProvenanceMismatch> {
        self.provenance_mismatch
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Clear stale embeddings after a provenance change, persist `active`,
    /// rebuild the BM25-only in-memory index, and clear the mismatch flag.
    pub async fn reset_embedding_provenance(&self, active: EmbeddingProvenance) -> Result<()> {
        let Some(db) = self.db.clone() else {
            return Ok(());
        };
        let _gate = self.index_write_gate.lock().await;
        let active_for_db = active.clone();
        let rebuilt = tokio::task::spawn_blocking(move || -> Result<HybridIndex> {
            let write_txn = db.begin_write()?;
            {
                let mut embeddings = write_txn.open_table(EMBEDDINGS_TABLE)?;
                let keys: Vec<String> = embeddings
                    .iter()?
                    .filter_map(|entry| entry.ok().map(|(k, _)| k.value().to_string()))
                    .collect();
                for k in keys {
                    embeddings.remove(k.as_str())?;
                }
                let mut meta = write_txn.open_table(METADATA_TABLE)?;
                let json = serde_json::to_string(&active_for_db)?;
                meta.insert(EMBEDDING_PROVENANCE_KEY, json.as_str())?;
            }
            write_txn.commit()?;
            rebuild_hybrid_index_from_db(&db, active_for_db.dimension, false)
        })
        .await??;

        *self.index.write().unwrap_or_else(|e| e.into_inner()) = rebuilt;
        *self
            .stored_provenance
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(active);
        *self
            .provenance_mismatch
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    /// Rebuild the in-memory hybrid index from `episodes.redb` to reclaim
    /// accumulated tombstones from deletions. Returns `true` if compacted.
    pub async fn compact_index(&self) -> Result<bool> {
        let _gate = self.index_write_gate.lock().await;
        self.compact_index_locked().await
    }

    async fn compact_index_locked(&self) -> Result<bool> {
        let Some(db) = self.db.clone() else {
            return Ok(false);
        };
        let dim = self.dimension;
        let load_embeddings = self.provenance_mismatch().is_none();
        let rebuilt = tokio::task::spawn_blocking(move || {
            rebuild_hybrid_index_from_db(&db, dim, load_embeddings)
        })
        .await??;
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = rebuilt;
        Ok(true)
    }

    /// Store an episode.
    ///
    /// In degraded mode ([`Self::is_degraded`]) the disk write is
    /// skipped and the call returns `Ok(())`. The in-memory hybrid
    /// index is updated with the summary so [`Self::find_relevant_hybrid`]
    /// (which is index-only when populated) can match it for ranking,
    /// but full episode bodies come from disk — so the public read
    /// methods ([`Self::find_relevant`], [`Self::find_relevant_hybrid`])
    /// still return empty on a degraded handle because there is no
    /// DB to fetch bodies from. The intent is "writes accepted, reads
    /// empty," not in-memory persistence.
    pub async fn store(&self, episode: Episode) -> Result<()> {
        let _gate = self.index_write_gate.lock().await;
        let episode_id = episode.id.clone();
        let episode_id_for_index = episode_id.clone();
        let summary = episode.summary.clone();

        // Degraded fallback: skip the disk write, update the in-memory
        // index, return success. See type-level docs on `EpisodeStore`.
        let Some(db) = self.db.clone() else {
            match self.index.write() {
                Ok(mut idx) => idx.insert(&episode_id_for_index, &summary, None),
                Err(e) => warn!("index write lock poisoned, skipping update: {e}"),
            }
            return Ok(());
        };

        let cwd = episode.working_dir.to_string_lossy().to_string();
        let episode_json =
            serde_json::to_string(&episode).wrap_err("failed to serialize episode")?;

        tokio::task::spawn_blocking(move || {
            let write_txn = db.begin_write()?;
            {
                // Store episode
                let mut table = write_txn.open_table(EPISODES_TABLE)?;
                table.insert(episode_id.as_str(), episode_json.as_str())?;

                // Update cwd index
                let mut index = write_txn.open_table(CWD_INDEX_TABLE)?;
                let existing: Vec<String> = index
                    .get(cwd.as_str())?
                    .map(|v| parse_episode_ids_with_salvage(v.value()))
                    .unwrap_or_default();

                let mut ids = existing;
                if !ids.contains(&episode_id) {
                    ids.push(episode_id);
                }
                let ids_json = serde_json::to_string(&ids)?;
                index.insert(cwd.as_str(), ids_json.as_str())?;
            }
            write_txn.commit()?;
            Ok::<_, eyre::Report>(())
        })
        .await??;

        // Update in-memory hybrid index (text only, no embedding yet)
        match self.index.write() {
            Ok(mut idx) => idx.insert(&episode_id_for_index, &summary, None),
            Err(e) => warn!("index write lock poisoned, skipping update: {e}"),
        }

        Ok(())
    }

    /// Insert an episode and return a permit only when this caller must run
    /// recall/embedding work. Canonical and degraded handles serialize on a
    /// per-episode OS lock; the durable done marker is written by
    /// [`EpisodeHandoffPermit::complete`] only after all downstream work has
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
        let db = self.db.clone();
        let expected_width = self
            .index
            .read()
            .map(|idx| idx.vector_coverage().dimension)
            .unwrap_or(DEFAULT_DIMENSION);
        let (permit, indexed) = tokio::task::spawn_blocking(
            move || -> Result<(Option<EpisodeHandoffPermit>, Option<Episode>), eyre::Report> {
                if let Some(root) = marker_root {
                    std::fs::create_dir_all(&root)
                        .wrap_err("failed to create conversation handoff marker directory")?;
                    let episode_id = episode.id.clone();
                    let lock_file = lock_handoff(&root.join(format!("{episode_id}.lock")))?;
                    // The first claim fixes the episode's body for every
                    // handle, canonical or degraded, and every later
                    // compaction: it lives beside the lock, which both can
                    // read, and is written before the canonical row. A corrupt
                    // claim counts as none and is rewritten. The redb row is
                    // the durable body, so it wins over a claim that disagrees
                    // (one rewritten that way, or a row from a build without
                    // claims); the claim is then rewritten to match it.
                    let claim = root.join(format!("{episode_id}.claim.json"));
                    let claimed = read_handoff_file(&claim)?
                        .and_then(|raw| serde_json::from_slice::<Episode>(&raw).ok());
                    let claimed_summary = claimed.as_ref().map(|c| c.summary.clone());
                    let stored = match db.as_ref() {
                        Some(db) => read_episode(db, &episode_id)?,
                        None => None,
                    };
                    let winner = stored.or(claimed).unwrap_or(episode);
                    if claimed_summary.as_deref() != Some(winner.summary.as_str()) {
                        publish(&claim, &serde_json::to_vec(&winner)?)?;
                    }
                    let inserted = match db.as_ref() {
                        Some(db) => insert_episode_if_absent(db, &winner)?,
                        None => false,
                    };
                    let indexed = inserted.then(|| winner.clone());
                    // A canonical handle is done once its redb holds the
                    // vector; a degraded one, which cannot make recall or the
                    // vector durable, once any handle completed.
                    // Each index is durable for this handoff once it holds
                    // the winning episode's vector at its current width, read
                    // from that index: a canonical episode store, its redb
                    // embedding; a canonical recall, its record and vector.
                    // One never stands in for the other (#3228 review): each
                    // opens on its own and may have fallen back to memory
                    // alone. A degraded handle makes nothing durable.
                    let store_pending = match db.as_ref() {
                        Some(db) => embedding_width(db, &episode_id)? != Some(expected_width),
                        None => false,
                    };
                    let recall_pending = match recall.as_ref().filter(|r| !r.is_degraded()) {
                        Some(recall) => recall.needs_vectors(&[record_from_episode(&winner)])?[0],
                        None => false,
                    };
                    let done = root.join(format!("{episode_id}.done"));
                    let completed = match read_completion(&done)? {
                        // Not completed yet, or an earlier attempt died
                        // before completion: (re)run the downstream work.
                        Completion::Incomplete => None,
                        _ if !store_pending && !recall_pending => return Ok((None, indexed)),
                        // Completed by a handle whose episode store or recall
                        // was degraded, or before an embedder change: this one
                        // makes them durable. The permit offers the recorded
                        // vector when it was embedded from the winning text;
                        // whether it fits the current embedder is checked
                        // where that embedder is known.
                        Completion::Embedded(record) if record.summary == winner.summary => {
                            Some(record)
                        }
                        // A vector of another text, or none recorded: embed
                        // again rather than skip the backfill.
                        Completion::Embedded(_) | Completion::Unrecorded => None,
                    };
                    let permit = EpisodeHandoffPermit {
                        episode: winner.clone(),
                        completed,
                        marker_root: Some(root),
                        _lock_file: Some(lock_file),
                    };
                    return Ok((Some(permit), Some(winner)));
                }

                // In-memory stores need no cross-process marker: the redb write
                // itself is the idempotency boundary.
                let Some(db) = db else {
                    return Ok((None, None));
                };
                if insert_episode_if_absent(&db, &episode)? {
                    let permit = EpisodeHandoffPermit {
                        episode: episode.clone(),
                        completed: None,
                        marker_root: None,
                        _lock_file: None,
                    };
                    Ok((Some(permit), Some(episode)))
                } else {
                    Ok((None, None))
                }
            },
        )
        .await??;

        if let Some(episode) = indexed {
            match self.index.write() {
                Ok(mut idx) => idx.insert(&episode.id, &episode.summary, None),
                Err(e) => warn!("index write lock poisoned, skipping update: {e}"),
            }
        }
        Ok(permit)
    }

    /// Look up one episode by its durable id. The Conversation handoff uses
    /// this for restart/idempotency assertions; degraded handles return
    /// `Ok(None)` because they have no readable database.
    pub async fn get_by_id(&self, episode_id: &str) -> Result<Option<Episode>> {
        let Some(db) = self.db.clone() else {
            return Ok(None);
        };
        let ep_id = episode_id.to_string();
        tokio::task::spawn_blocking(move || {
            let read_txn = db.begin_read()?;
            let table = read_txn.open_table(EPISODES_TABLE)?;
            let Some(json) = table.get(ep_id.as_str())? else {
                return Ok(None);
            };
            let episode = serde_json::from_str::<Episode>(json.value())
                .wrap_err("failed to deserialize stored episode")?;
            Ok(Some(episode))
        })
        .await?
    }

    /// Find episodes relevant to a query in the given directory.
    ///
    /// Delegates to `find_relevant_hybrid` (BM25-only, no embedding) and
    /// post-filters by CWD. Falls back to a direct DB scan if the hybrid
    /// index is empty.
    pub async fn find_relevant(
        &self,
        cwd: &Path,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Episode>> {
        self.find_relevant_filtered(cwd, query, limit, None).await
    }

    /// NEW-06 defense-in-depth: CWD-scoped relevance search with an
    /// optional `min_best_modality` floor applied to the BM25 score
    /// (the only modality available on the no-embedder fallback path).
    ///
    /// The agent loop calls this when no embedder is configured so
    /// pipeline workers spawned without the parent embedder still
    /// drop sub-threshold matches BEFORE injection — even though the
    /// `find_relevant_hybrid` path inside this fallback only has BM25
    /// scores. A score of `1.0` on BM25 still passes; loose
    /// cross-domain "shared token" matches (the NEW-06 contamination
    /// pattern) do not.
    ///
    /// `min_best_modality == None` matches [`Self::find_relevant`]
    /// semantics exactly.
    pub(crate) async fn find_relevant_filtered(
        &self,
        cwd: &Path,
        query: &str,
        limit: usize,
        min_best_modality: Option<f32>,
    ) -> Result<Vec<Episode>> {
        // Check if hybrid index has documents
        let index_populated = self
            .index
            .read()
            .map(|idx| !idx.is_empty())
            .unwrap_or(false);

        if index_populated {
            // Inner-fetch sizing — codex P2 rounds 4 and 5 follow-up:
            //
            // The hybrid index is global (not cwd-scoped). After we
            // ask for the top-N candidates, we apply the cwd filter
            // locally. If we used the standard `limit * 4` pool, a
            // shared episode store with many foreign-cwd matches that
            // clear the same floor could truncate a current-cwd
            // match out BEFORE the cwd filter ever sees it — flipping
            // the "return empty when floor set" branch into a false-
            // negative for legitimately relevant local memories.
            //
            // Two regimes:
            // * No floor → keep the legacy `limit * 4` over-fetch.
            //   Without a floor there is no natural cap on the
            //   candidate set; growing the pool unboundedly would be
            //   wasted work and the legacy fall-through to
            //   `find_relevant_db_scan` already handles the no-cwd-
            //   match case.
            // * Floor supplied → size the inner fetch from the actual
            //   corpus (`HybridIndex::len`). Round 4 used
            //   `FLOOR_PREFILTER_POOL = HNSW_CAPACITY = 10_000`, but
            //   codex round 5 flagged that the BM25 inverted index
            //   keeps inserting documents AFTER HNSW saturates, so a
            //   corpus larger than 10K BM25-only docs could still
            //   truncate a local floor-clearing match. Reading the
            //   corpus size directly closes that gap without
            //   over-allocating for small stores.
            let corpus_size = self
                .index
                .read()
                .map(|idx| idx.len())
                .unwrap_or(crate::hybrid_search::FLOOR_PREFILTER_POOL);
            let inner_limit = if min_best_modality.is_some() {
                corpus_size
            } else {
                limit * 4
            };
            let candidates = self
                .find_relevant_hybrid_scored_filtered(
                    query,
                    None,
                    inner_limit,
                    min_best_modality,
                    false,
                )
                .await?;
            let filtered: Vec<Episode> = candidates
                .into_iter()
                .filter(|(ep, _)| ep.working_dir == cwd)
                .map(|(ep, _)| ep)
                .take(limit)
                .collect();

            if !filtered.is_empty() {
                return Ok(filtered);
            }
            // NEW-06 codex follow-up: when a caller passed a
            // `min_best_modality` floor and the scored+CWD-filtered set
            // came back empty (with an exhaustive `inner_limit`), the
            // correct answer is empty — nothing in the index cleared
            // the contamination floor for this cwd. Falling through to
            // the unscored `find_relevant_db_scan` would silently
            // bypass the floor (the scan is keyword-substring only
            // with no scoring infrastructure), which is exactly the
            // contamination pattern this filter exists to prevent.
            //
            // Only fall through to the unscored DB scan when no floor
            // was requested (legacy `find_relevant` semantics).
            if min_best_modality.is_some() {
                return Ok(Vec::new());
            }
            // Fall through to DB scan if hybrid returned no CWD matches
            // AND no contamination floor was requested.
        }

        // Fallback: direct DB scan (for empty index or no CWD matches).
        // The DB scan path is keyword-substring based with no scoring
        // infrastructure, so we can't apply `min_best_modality` here
        // without rewriting it. We only reach this path when the caller
        // did not request a floor (see early-return above), so legacy
        // unscored behaviour is preserved without bypassing the
        // contamination filter when one was asked for.
        self.find_relevant_db_scan(cwd, query, limit).await
    }

    /// Direct DB scan fallback for CWD-scoped relevance search.
    async fn find_relevant_db_scan(
        &self,
        cwd: &Path,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Episode>> {
        // Degraded fallback: no DB to scan; return empty.
        let Some(db) = self.db.clone() else {
            return Ok(Vec::new());
        };
        let cwd_str = cwd.to_string_lossy().to_string();
        let query = query.to_lowercase();

        tokio::task::spawn_blocking(move || {
            let read_txn = db.begin_read()?;
            let episodes_table = read_txn.open_table(EPISODES_TABLE)?;
            let index_table = read_txn.open_table(CWD_INDEX_TABLE)?;

            // Get episode IDs for this cwd
            let episode_ids: Vec<String> = index_table
                .get(cwd_str.as_str())?
                .map(|v| parse_episode_ids_with_salvage(v.value()))
                .unwrap_or_default();

            // Tokenize query consistently (#127): split on non-alphanumeric, filter short tokens
            let terms: Vec<String> = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() >= 2)
                .map(|w| w.to_string())
                .collect();

            // Load and filter episodes
            let mut results: Vec<(Episode, usize)> = Vec::new();

            for id in episode_ids {
                if let Some(json) = episodes_table.get(id.as_str())? {
                    if let Ok(episode) = serde_json::from_str::<Episode>(json.value()) {
                        // Tokenize summary the same way for word-boundary matching (#130)
                        let summary_tokens: Vec<String> = episode
                            .summary
                            .to_lowercase()
                            .split(|c: char| !c.is_alphanumeric())
                            .filter(|w| w.len() >= 2)
                            .map(|w| w.to_string())
                            .collect();
                        let relevance = terms
                            .iter()
                            .filter(|term| summary_tokens.contains(term))
                            .count();

                        if relevance > 0 {
                            results.push((episode, relevance));
                        }
                    }
                }
            }

            // Sort by relevance (descending) then by date (descending)
            results.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.0.created_at.cmp(&a.0.created_at))
            });

            Ok(results.into_iter().take(limit).map(|(e, _)| e).collect())
        })
        .await?
    }

    /// Store an embedding for an episode.
    ///
    /// In degraded mode the disk write is skipped and the call
    /// returns `Ok(())`. The in-memory hybrid index is updated with
    /// the embedding, but the public read methods still return
    /// empty for the same reason as [`Self::store`] — they need
    /// disk-backed bodies. Follows the same "writes accepted, reads
    /// empty" contract.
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
        let Some(db) = self.db.clone() else {
            return Ok(Vec::new());
        };
        let expected = self
            .index
            .read()
            .map(|idx| idx.vector_coverage().dimension)
            .unwrap_or(DEFAULT_DIMENSION);

        tokio::task::spawn_blocking(move || {
            let read_txn = db.begin_read()?;
            let episodes_table = read_txn.open_table(EPISODES_TABLE)?;
            let embeddings_table = read_txn.open_table(EMBEDDINGS_TABLE)?;
            let mut out = Vec::new();

            for entry in episodes_table.iter()? {
                let (key, value) = entry?;
                let ep_id = key.value().to_string();
                let Ok(episode) = serde_json::from_str::<Episode>(value.value()) else {
                    continue;
                };
                // An episode with no summary has nothing to embed; skip it
                // rather than sending empty text to a provider.
                if episode.summary.trim().is_empty() {
                    continue;
                }
                let width = embeddings_table
                    .get(ep_id.as_str())
                    .ok()
                    .flatten()
                    .and_then(|v| bincode::deserialize::<Vec<f32>>(v.value()).ok())
                    .map(|v| v.len());
                if width != Some(expected) {
                    out.push((ep_id, episode.summary));
                }
            }
            Ok::<_, eyre::Report>(out)
        })
        .await?
    }

    pub async fn store_embedding(&self, episode_id: &str, embedding: Vec<f32>) -> Result<()> {
        let _gate = self.index_write_gate.lock().await;
        // Degraded fallback: skip the disk write, update the in-memory
        // embedding entry only, return success.
        let Some(db) = self.db.clone() else {
            match self.index.write() {
                Ok(mut idx) => {
                    let _ = idx.add_embedding(episode_id, &embedding);
                }
                Err(e) => warn!("index write lock poisoned, skipping embedding update: {e}"),
            }
            return Ok(());
        };
        let ep_id = episode_id.to_string();
        let emb_bytes = bincode::serialize(&embedding).wrap_err("failed to serialize embedding")?;

        tokio::task::spawn_blocking(move || {
            let write_txn = db.begin_write()?;
            {
                let mut table = write_txn.open_table(EMBEDDINGS_TABLE)?;
                table.insert(ep_id.as_str(), emb_bytes.as_slice())?;
            }
            write_txn.commit()?;
            Ok::<_, eyre::Report>(())
        })
        .await??;

        // Attach embedding to the existing in-memory index entry.
        match self.index.write() {
            Ok(mut idx) => {
                idx.add_embedding(episode_id, &embedding);
            }
            Err(e) => warn!("index write lock poisoned, skipping embedding update: {e}"),
        }

        Ok(())
    }

    /// Delete an episode by its ID. Removes from all DB tables and the in-memory index.
    ///
    /// Returns `true` if the episode existed and was deleted.
    ///
    /// In degraded mode the disk delete is skipped; this attempts to
    /// remove the entry from the in-memory index only and returns
    /// `false` (there is nothing the degraded handle can authoritatively
    /// claim was persisted).
    pub async fn delete_by_id(&self, episode_id: &str) -> Result<bool> {
        let _gate = self.index_write_gate.lock().await;
        // Degraded fallback: no DB to delete from; clear the in-memory
        // entry (if any) and report `false`.
        let Some(db) = self.db.clone() else {
            match self.index.write() {
                Ok(mut idx) => {
                    let _ = idx.remove(episode_id);
                }
                Err(e) => warn!("index write lock poisoned, skipping removal: {e}"),
            }
            return Ok(false);
        };
        let ep_id = episode_id.to_string();
        let marker_root = self.handoff_marker_root.clone();

        let found = tokio::task::spawn_blocking(move || {
            // An episode a handoff wrote is deleted under that handoff's lock,
            // its claim and completion first, so no later handoff restores
            // the deleted body or reuses its vector (#3228 review). A delete
            // cut short after that leaves the row, and the episode, in place.
            let marker = |root: &Path, ext: &str| root.join(format!("{ep_id}.{ext}"));
            let root = marker_root.filter(|root| marker(root, "lock").exists());
            let _held = match root {
                Some(root) => {
                    let held = lock_handoff(&marker(&root, "lock"))?;
                    for ext in ["claim.json", "done"] {
                        match std::fs::remove_file(marker(&root, ext)) {
                            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                                return Err(eyre::Report::new(e)
                                    .wrap_err("failed to remove conversation handoff marker"));
                            }
                            _ => {}
                        }
                    }
                    Some(held)
                }
                None => None,
            };
            let write_txn = db.begin_write()?;
            let existed = {
                // Remove from episodes table
                let mut episodes = write_txn.open_table(EPISODES_TABLE)?;
                let old = episodes.remove(ep_id.as_str())?;

                if let Some(old_json) = &old {
                    // Parse to get the cwd so we can update the cwd index
                    if let Ok(episode) = serde_json::from_str::<Episode>(old_json.value()) {
                        let cwd = episode.working_dir.to_string_lossy().to_string();
                        let mut cwd_index = write_txn.open_table(CWD_INDEX_TABLE)?;
                        // Read and drop the immutable borrow before mutating.
                        // Salvage on corrupt JSON (parity with `store`):
                        // defaulting to an empty list here would remove the
                        // whole cwd entry and orphan every other episode
                        // indexed under it.
                        let existing: Option<Vec<String>> = cwd_index
                            .get(cwd.as_str())?
                            .map(|ids_json| parse_episode_ids_with_salvage(ids_json.value()));
                        if let Some(mut ids) = existing {
                            ids.retain(|id| id != &ep_id);
                            if ids.is_empty() {
                                cwd_index.remove(cwd.as_str())?;
                            } else {
                                let new_json = serde_json::to_string(&ids)?;
                                cwd_index.insert(cwd.as_str(), new_json.as_str())?;
                            }
                        }
                    }
                }

                // Remove embedding
                let mut embeddings = write_txn.open_table(EMBEDDINGS_TABLE)?;
                embeddings.remove(ep_id.as_str())?;

                old.is_some()
            };
            write_txn.commit()?;
            Ok::<_, eyre::Report>(existed)
        })
        .await??;

        // Remove from in-memory hybrid index and compact if tombstones crossed threshold
        if found {
            let needs_compaction = match self.index.write() {
                Ok(mut idx) => {
                    idx.remove(episode_id);
                    idx.needs_compaction()
                }
                Err(e) => {
                    warn!("index write lock poisoned, skipping removal: {e}");
                    false
                }
            };
            if needs_compaction {
                if let Err(e) = self.compact_index_locked().await {
                    warn!("failed to compact hybrid index after deletes: {e}");
                }
            }
        }

        Ok(found)
    }

    /// Hybrid search across all episodes (not cwd-scoped).
    ///
    /// Backward-compatible wrapper around [`Self::find_relevant_hybrid_scored`]
    /// that drops the similarity score. Callers that need to gate episode
    /// injection on a minimum similarity (e.g. the agent loop's "Relevant
    /// Past Experiences" system message) should call the `_scored` variant
    /// directly so cross-session contamination is filtered out (NEW-06).
    pub async fn find_relevant_hybrid(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
    ) -> Result<Vec<Episode>> {
        let scored = self
            .find_relevant_hybrid_scored(query, query_embedding, limit)
            .await?;
        Ok(scored.into_iter().map(|(ep, _)| ep).collect())
    }

    /// Hybrid search across all episodes (not cwd-scoped), returning each
    /// episode alongside a per-modality [`HybridScore`] breakdown.
    ///
    /// Results are sorted by descending `HybridScore::combined` (the
    /// same weighted-sum ranking as
    /// [`Self::find_relevant_hybrid`]). The breakdown lets callers
    /// apply a modality-aware minimum-similarity gate so a strong
    /// single-modality match (e.g. a keyword-perfect older episode
    /// without a stored embedding) isn't dropped just because the
    /// configured `bm25_weight` / `vector_weight` would down-weight the
    /// combined score below the gate. Without this, the agent loop's
    /// "Relevant Past Experiences" gate (NEW-06 fix) would strand
    /// legitimately relevant keyword-only matches.
    pub(crate) async fn find_relevant_hybrid_scored(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
    ) -> Result<Vec<(Episode, HybridScore)>> {
        self.find_relevant_hybrid_scored_filtered(query, query_embedding, limit, None, false)
            .await
    }

    /// Like [`Self::find_relevant_hybrid_scored`] but applies an
    /// optional `min_best_modality` floor on
    /// [`HybridScore::best_modality`] BEFORE the in-index
    /// combined-rank truncation to `limit`.
    ///
    /// This is the contamination-safe entry point for callers (such as
    /// the agent loop's "Relevant Past Experiences" injection) that
    /// would otherwise face the dead band where `limit` or more
    /// sub-threshold vector-only candidates crowd out a high-
    /// `best_modality` low-`combined` candidate (codex P2 round 2 on
    /// PR #1195). Pushing the floor down into the index ensures the
    /// guarantee holds regardless of memory-store size: if ANY
    /// candidate clears the floor, it reaches the returned set
    /// (subject to `limit`).
    ///
    /// `min_best_modality == None` matches
    /// [`Self::find_relevant_hybrid_scored`] semantics exactly.
    pub async fn find_relevant_hybrid_scored_filtered(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
        min_best_modality: Option<f32>,
        exclude_conversation: bool,
    ) -> Result<Vec<(Episode, HybridScore)>> {
        // When excluding conversation episodes (task recall, #1587), the
        // index has no source field, so over-fetch and filter AFTER
        // resolving episodes, then truncate to `limit`. Excluding is a
        // SAFETY guarantee (a conversation episode can never enter task
        // recall regardless of over-fetch size); the over-fetch only
        // improves COMPLETENESS — under extreme conversation-episode
        // density task recall may still return fewer than `limit`, which is
        // safe (less recall, never contamination).
        const FILTER_OVERFETCH: usize = 8;
        let search_limit = if exclude_conversation {
            limit.saturating_mul(FILTER_OVERFETCH).max(limit)
        } else {
            limit
        };
        // Search the in-memory index
        let matches = {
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

        // Fetch full episodes from DB. Preserve (id, score) pairing so
        // callers can gate on a similarity threshold.
        let id_scores: Vec<(String, HybridScore)> = matches;
        // Degraded fallback: there is no on-disk store to read from.
        // The hybrid index only knows about episodes inserted in this
        // process's lifetime (which is empty at open for a degraded
        // handle) so returning an empty Vec is correct.
        let Some(db) = self.db.clone() else {
            return Ok(Vec::new());
        };

        tokio::task::spawn_blocking(move || {
            let read_txn = db.begin_read()?;
            let table = read_txn.open_table(EPISODES_TABLE)?;

            // Build id -> score map and an id-order index so we can
            // attach the matching score to each fetched episode while
            // preserving the hybrid ranking order.
            let score_by_id: std::collections::HashMap<&str, HybridScore> =
                id_scores.iter().map(|(id, s)| (id.as_str(), *s)).collect();
            let id_order: std::collections::HashMap<&str, usize> = id_scores
                .iter()
                .enumerate()
                .map(|(i, (id, _))| (id.as_str(), i))
                .collect();

            let mut scored: Vec<(Episode, HybridScore)> = Vec::new();
            for (id, _) in &id_scores {
                if let Some(json) = table.get(id.as_str())? {
                    if let Ok(episode) = serde_json::from_str::<Episode>(json.value()) {
                        let score =
                            score_by_id
                                .get(episode.id.as_str())
                                .copied()
                                .unwrap_or(HybridScore {
                                    combined: 0.0,
                                    bm25: 0.0,
                                    vector: 0.0,
                                });
                        scored.push((episode, score));
                    }
                }
            }

            // Preserve the ranking order from hybrid search
            scored.sort_by_key(|(e, _)| id_order.get(e.id.as_str()).copied().unwrap_or(usize::MAX));

            if exclude_conversation {
                scored.retain(|(e, _)| e.source != EpisodeSource::Conversation);
            }
            scored.truncate(limit);
            Ok(scored)
        })
        .await?
    }
}

#[cfg(test)]
mod t14_store_tests {
    use super::*;
    use crate::episode::EpisodeOutcome;

    fn make_episode(id: &str, summary: &str) -> Episode {
        Episode {
            schema_version: 1,
            id: id.to_string(),
            task_id: octos_core::TaskId::new(),
            agent_id: octos_core::AgentId::new("test-agent"),
            working_dir: PathBuf::from("/tmp/work"),
            summary: summary.to_string(),
            outcome: EpisodeOutcome::Success,
            source: EpisodeSource::Task,
            key_decisions: vec![],
            files_modified: vec![],
            created_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn t14_same_dimension_model_switch_triggers_provenance_mismatch_and_blocks_mixed_vectors()
    {
        let dir = tempfile::tempdir().unwrap();
        let prov_a = EmbeddingProvenance::new("openai", "text-embedding-3-small", 4);
        let prov_b = EmbeddingProvenance::new("cohere", "embed-v4-1536", 4);

        {
            let store = EpisodeStore::open_with_provenance(dir.path(), prov_a.clone())
                .await
                .unwrap();
            assert!(store.provenance_mismatch().is_none());
            assert_eq!(store.stored_embedding_provenance(), Some(prov_a.clone()));
            let ep = make_episode("ep-1", "rust memory vector search");
            store.store(ep).await.unwrap();
            store
                .store_embedding("ep-1", vec![1.0, 0.0, 0.0, 0.0])
                .await
                .unwrap();
            assert_eq!(store.vector_coverage().vectorized, 1);
        }

        // Re-open with a DIFFERENT model of the SAME dimension (4):
        // must detect mismatch and skip loading incompatible vectors into HNSW.
        let store_b = EpisodeStore::open_with_provenance(dir.path(), prov_b.clone())
            .await
            .unwrap();
        let mismatch = store_b
            .provenance_mismatch()
            .expect("same-dimension model switch must be flagged as provenance mismatch");
        assert_eq!(mismatch.stored, prov_a);
        assert_eq!(mismatch.active, prov_b);
        assert_eq!(
            store_b.vector_coverage().vectorized,
            0,
            "mismatched-provenance vectors must not be loaded into HNSW"
        );
        assert_eq!(
            store_b.vector_coverage().total,
            1,
            "BM25 text search must remain available during mismatch"
        );

        // Resetting provenance clears stale vectors and clears the mismatch flag.
        store_b
            .reset_embedding_provenance(prov_b.clone())
            .await
            .unwrap();
        assert!(store_b.provenance_mismatch().is_none());
        assert_eq!(store_b.stored_embedding_provenance(), Some(prov_b));
    }

    #[tokio::test]
    async fn t14_delete_auto_compacts_index_when_tombstone_ratio_exceeds_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let store = EpisodeStore::open_with_dimension(dir.path(), 4)
            .await
            .unwrap();
        for i in 0..80 {
            let id = format!("ep-{i}");
            let ep = make_episode(&id, &format!("episode summary token {i}"));
            store.store(ep).await.unwrap();
            store
                .store_embedding(&id, vec![1.0, (i as f32) * 0.01, 0.0, 0.0])
                .await
                .unwrap();
        }
        // Delete 64 of 80 docs (hits COMPACT_MIN_TOMBSTONES = 64 and > 25% of 16 live docs)
        for i in 0..64 {
            assert!(store.delete_by_id(&format!("ep-{i}")).await.unwrap());
        }
        let idx = store.index.read().unwrap();
        assert_eq!(idx.live_docs(), 16);
        assert_eq!(
            idx.tombstoned_docs(),
            0,
            "auto-compaction must clear tombstones once threshold is crossed"
        );
        assert_eq!(idx.len(), 16);
    }
}

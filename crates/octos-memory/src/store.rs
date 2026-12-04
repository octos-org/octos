//! Episode store: persistent storage for episodes using redb (pure Rust).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use eyre::{Result, WrapErr};
use redb::{Database as RedbDatabase, ReadableTable, TableDefinition};
use rusqlite::{Connection, OptionalExtension, params};
use tracing::{debug, info, warn};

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
const MIGRATED_FROM_REDB_KEY: &str = "migrated_from_redb";
const SQLITE_DB_FILENAME: &str = "episodes.db";
const LEGACY_REDB_FILENAME: &str = "episodes.redb";
const LEGACY_REDB_BAK_FILENAME: &str = "episodes.redb.bak";

/// Thread-safe handle to the SQLite WAL episode store (`episodes.db`) or an
/// isolated in-memory SQLite database (`EpisodeStore::in_memory`).
struct EpisodeSqliteDb {
    conn: StdMutex<Connection>,
}

impl EpisodeSqliteDb {
    fn open_file(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).wrap_err_with(|| {
            format!("failed to open SQLite episode store at {}", path.display())
        })?;
        configure_episode_sqlite(&conn, true)?;
        Ok(Self {
            conn: StdMutex::new(conn),
        })
    }

    fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()
            .wrap_err("failed to open in-memory SQLite episode store")?;
        configure_episode_sqlite(&conn, false)?;
        Ok(Self {
            conn: StdMutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn configure_episode_sqlite(conn: &Connection, wal: bool) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .wrap_err("failed to configure SQLite busy_timeout")?;
    if wal {
        conn.pragma_update(None, "journal_mode", "WAL")
            .wrap_err("failed to enable SQLite WAL mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .wrap_err("failed to set SQLite synchronous=NORMAL")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS episodes (
             id TEXT PRIMARY KEY,
             json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS cwd_index (
             cwd TEXT PRIMARY KEY,
             ids_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS embeddings (
             id TEXT PRIMARY KEY,
             data BLOB NOT NULL
         );
         CREATE TABLE IF NOT EXISTS metadata (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );",
    )
    .wrap_err("failed to initialize SQLite episode tables")?;
    Ok(())
}

/// Automatic one-shot migration from legacy `episodes.redb` into SQLite WAL
/// `episodes.db`, renaming the migrated `.redb` file to `episodes.redb.bak`.
///
/// Uses `BEGIN IMMEDIATE` + `INSERT OR IGNORE` so concurrent openers racing on
/// first boot cannot duplicate rows or fail the migration.
fn migrate_legacy_redb_if_needed(db: &EpisodeSqliteDb, data_dir: &Path) -> Result<()> {
    let legacy_path = data_dir.join(LEGACY_REDB_FILENAME);
    if !legacy_path.exists() {
        return Ok(());
    }

    // Skip if already migrated or SQLite already holds rows.
    let should_migrate = {
        let conn = db.lock();
        let migrated: Option<String> = conn
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                params![MIGRATED_FROM_REDB_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let episode_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM episodes", [], |row| row.get(0))?;
        migrated.is_none() && episode_count == 0
    };
    if !should_migrate {
        return Ok(());
    }

    let legacy_db = match RedbDatabase::open(&legacy_path) {
        Ok(db) => db,
        Err(redb::DatabaseError::DatabaseAlreadyOpen) => {
            return Err(eyre::Report::new(EpisodeStoreLocked { path: legacy_path }));
        }
        Err(err) => {
            return Err(eyre::Report::new(err).wrap_err(format!(
                "failed to open legacy redb store at {} for SQLite WAL migration",
                legacy_path.display()
            )));
        }
    };

    let mut episodes: Vec<(String, String)> = Vec::new();
    let mut cwd_rows: Vec<(String, String)> = Vec::new();
    let mut embeddings: Vec<(String, Vec<u8>)> = Vec::new();
    let mut metadata_rows: Vec<(String, String)> = Vec::new();

    {
        let read_txn = legacy_db.begin_read()?;
        if let Ok(table) = read_txn.open_table(EPISODES_TABLE) {
            for entry in table.iter()? {
                let (k, v) = entry?;
                episodes.push((k.value().to_string(), v.value().to_string()));
            }
        }
        if let Ok(table) = read_txn.open_table(CWD_INDEX_TABLE) {
            for entry in table.iter()? {
                let (k, v) = entry?;
                cwd_rows.push((k.value().to_string(), v.value().to_string()));
            }
        }
        if let Ok(table) = read_txn.open_table(EMBEDDINGS_TABLE) {
            for entry in table.iter()? {
                let (k, v) = entry?;
                embeddings.push((k.value().to_string(), v.value().to_vec()));
            }
        }
        if let Ok(table) = read_txn.open_table(METADATA_TABLE) {
            for entry in table.iter()? {
                let (k, v) = entry?;
                metadata_rows.push((k.value().to_string(), v.value().to_string()));
            }
        }
    }
    drop(legacy_db);

    {
        let mut conn = db.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO episodes (id, json) VALUES (?1, ?2)")?;
            for (k, v) in &episodes {
                stmt.execute(params![k, v])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO cwd_index (cwd, ids_json) VALUES (?1, ?2)")?;
            for (k, v) in &cwd_rows {
                stmt.execute(params![k, v])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO embeddings (id, data) VALUES (?1, ?2)")?;
            for (k, v) in &embeddings {
                stmt.execute(params![k, v])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)")?;
            for (k, v) in &metadata_rows {
                stmt.execute(params![k, v])?;
            }
            stmt.execute(params![MIGRATED_FROM_REDB_KEY, "1"])?;
        }
        tx.commit()?;
    }

    let bak_path = data_dir.join(LEGACY_REDB_BAK_FILENAME);
    if !bak_path.exists() {
        match std::fs::rename(&legacy_path, &bak_path) {
            Ok(()) => {
                info!(
                    from = %legacy_path.display(),
                    to = %bak_path.display(),
                    episodes = episodes.len(),
                    embeddings = embeddings.len(),
                    "migrated legacy episodes.redb to SQLite WAL episodes.db"
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                warn!(
                    from = %legacy_path.display(),
                    to = %bak_path.display(),
                    error = %err,
                    "migrated episodes to SQLite WAL but could not rename episodes.redb to .bak"
                );
            }
        }
    }

    Ok(())
}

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
fn insert_episode_if_absent(db: &EpisodeSqliteDb, episode: &Episode) -> Result<bool> {
    let episode_id = episode.id.clone();
    let cwd = episode.working_dir.to_string_lossy().to_string();
    let episode_json = serde_json::to_string(episode).wrap_err("failed to serialize episode")?;
    let mut conn = db.lock();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM episodes WHERE id = ?1",
            params![episode_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    let inserted = if exists.is_some() {
        false
    } else {
        tx.execute(
            "INSERT INTO episodes (id, json) VALUES (?1, ?2)",
            params![episode_id.as_str(), episode_json.as_str()],
        )?;
        let existing_raw: Option<String> = tx
            .query_row(
                "SELECT ids_json FROM cwd_index WHERE cwd = ?1",
                params![cwd.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let existing: Vec<String> = existing_raw
            .as_deref()
            .map(parse_episode_ids_with_salvage)
            .unwrap_or_default();
        if !existing.contains(&episode_id) {
            let mut ids = existing;
            ids.push(episode_id);
            let ids_json = serde_json::to_string(&ids)?;
            tx.execute(
                "INSERT INTO cwd_index (cwd, ids_json) VALUES (?1, ?2)
                 ON CONFLICT(cwd) DO UPDATE SET ids_json = excluded.ids_json",
                params![cwd.as_str(), ids_json.as_str()],
            )?;
        }
        true
    };
    if inserted {
        tx.commit()?;
    }
    Ok(inserted)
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
    let Some(json) = json else {
        return Ok(None);
    };
    Ok(Some(
        serde_json::from_str(&json).wrap_err("failed to deserialize stored episode")?,
    ))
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
    let width = bytes.and_then(|bytes| {
        bincode::deserialize::<Vec<f32>>(&bytes)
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
    /// `Some(db)` when the SQLite WAL database was successfully opened.
    /// `None` only in legacy degraded fallback scenarios.
    db: Option<Arc<EpisodeSqliteDb>>,
    index: RwLock<HybridIndex>,
    /// Serializes redb+index mutations (`store`, `store_if_absent`,
    /// `store_embedding`, `delete_by_id`) with full-index rebuilds
    /// (`compact_index`, `reset_embedding_provenance`) so a rebuild can never
    /// swap an older snapshot over a newer write.
    index_write_gate: Arc<tokio::sync::Mutex<()>>,
    dimension: std::sync::atomic::AtomicUsize,
    /// Active embedding provenance this handle was opened or reset with, if any.
    active_provenance: RwLock<Option<EmbeddingProvenance>>,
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
    /// Last SQLite `PRAGMA data_version` observed on `db` when building or
    /// refreshing `index`. SQLite automatically increments `data_version`
    /// whenever another connection commits a write, letting concurrent handles
    /// refresh their in-memory hybrid index before ranking.
    last_data_version: std::sync::atomic::AtomicI64,
}

fn sqlite_data_version(db: &EpisodeSqliteDb) -> Result<i64> {
    let conn = db.lock();
    let version: i64 = conn.pragma_query_value(None, "data_version", |row| row.get(0))?;
    Ok(version)
}

fn read_stored_provenance(conn: &Connection) -> Result<Option<EmbeddingProvenance>> {
    let stored = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![EMBEDDING_PROVENANCE_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| serde_json::from_str::<EmbeddingProvenance>(&v).ok());
    Ok(stored)
}

fn compute_provenance_mismatch(
    active: Option<&EmbeddingProvenance>,
    stored: Option<&EmbeddingProvenance>,
) -> Option<EmbeddingProvenanceMismatch> {
    match (active, stored) {
        (Some(active), Some(stored)) if stored != active => Some(EmbeddingProvenanceMismatch {
            stored: stored.clone(),
            active: active.clone(),
        }),
        _ => None,
    }
}

struct HybridIndexSnapshot {
    index: HybridIndex,
    stored_provenance: Option<EmbeddingProvenance>,
    provenance_mismatch: Option<EmbeddingProvenanceMismatch>,
    data_version: i64,
}

/// Rebuild the in-memory `HybridIndex` alongside embedding provenance and
/// `PRAGMA data_version` from a single SQLite WAL read transaction so
/// provenance checks and loaded vectors always observe the exact same snapshot.
fn rebuild_hybrid_index_snapshot(
    db: &EpisodeSqliteDb,
    dimension: usize,
    active_provenance: Option<&EmbeddingProvenance>,
) -> Result<HybridIndexSnapshot> {
    let mut conn = db.lock();
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    // First SELECT pins the SQLite WAL read snapshot for this transaction so
    // provenance, data_version, episodes, and embeddings are mutually consistent.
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
        stored_provenance,
        provenance_mismatch,
        data_version,
    })
}

impl EpisodeStore {
    /// Create an isolated store whose database never touches the filesystem.
    ///
    /// Hosts use this when all persistent state belongs to their own broker.
    /// Unlike degraded mode, this is a functional database with normal reads
    /// and writes, discarded when the last handle is dropped.
    pub fn in_memory() -> Result<Self> {
        let db = EpisodeSqliteDb::open_in_memory()?;
        let data_version = sqlite_data_version(&db).unwrap_or(0);
        Ok(Self {
            db: Some(Arc::new(db)),
            index: RwLock::new(HybridIndex::new(DEFAULT_DIMENSION)),
            index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
            dimension: std::sync::atomic::AtomicUsize::new(DEFAULT_DIMENSION),
            active_provenance: RwLock::new(None),
            stored_provenance: RwLock::new(None),
            provenance_mismatch: RwLock::new(None),
            handoff_marker_root: None,
            last_data_version: std::sync::atomic::AtomicI64::new(data_version),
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
        _allow_degraded: bool,
        dimension: usize,
        active_provenance: Option<EmbeddingProvenance>,
    ) -> Result<Self> {
        let data_dir = data_dir.to_path_buf();
        tokio::fs::create_dir_all(&data_dir)
            .await
            .wrap_err("failed to create data directory")?;

        let db_path = data_dir.join(SQLITE_DB_FILENAME);
        let handoff_marker_root = data_dir.join("conversation-episode-handoff");

        type OpenBundle = (EpisodeSqliteDb, HybridIndexSnapshot);

        let active_for_open = active_provenance.clone();

        // SQLite WAL supports concurrent readers and writers across `octos serve`
        // and `octos gateway`, eliminating `open_or_degraded` silent memory drops.
        // We run the initial open, one-shot legacy `.redb` -> `.db` migration,
        // provenance check, and index rebuild on a blocking worker thread.
        let (db, snapshot): OpenBundle =
            tokio::task::spawn_blocking(move || -> Result<OpenBundle> {
                let db = EpisodeSqliteDb::open_file(&db_path)?;
                migrate_legacy_redb_if_needed(&db, &data_dir)?;

                // Seed initial provenance atomically if none is recorded yet;
                // `INSERT OR IGNORE` preserves any sibling opener's provenance.
                if let Some(active) = active_for_open.as_ref() {
                    let mut conn = db.lock();
                    let tx =
                        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    if read_stored_provenance(&tx)?.is_none() {
                        let json = serde_json::to_string(active)?;
                        tx.execute(
                            "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)",
                            params![EMBEDDING_PROVENANCE_KEY, json.as_str()],
                        )?;
                    }
                    tx.commit()?;
                }

                // Read persisted embedding provenance, data_version, and rebuild
                // the in-memory hybrid index from ONE SQLite WAL snapshot; skip
                // persisted vectors when provenance disagrees so incompatible
                // vector spaces are never silently mixed.
                let snapshot =
                    rebuild_hybrid_index_snapshot(&db, dimension, active_for_open.as_ref())?;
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

                // One summary instead of one line per episode. `insert` warns on
                // the first mismatch and counts the rest, so without this a
                // model change was either a single warning buried in the boot
                // log or (before) thousands of identical ones.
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
            db: Some(Arc::new(db)),
            index: RwLock::new(snapshot.index),
            index_write_gate: Arc::new(tokio::sync::Mutex::new(())),
            dimension: std::sync::atomic::AtomicUsize::new(dimension),
            active_provenance: RwLock::new(active_provenance),
            stored_provenance: RwLock::new(snapshot.stored_provenance),
            provenance_mismatch: RwLock::new(snapshot.provenance_mismatch),
            handoff_marker_root: Some(handoff_marker_root),
            last_data_version: std::sync::atomic::AtomicI64::new(snapshot.data_version),
        })
    }

    fn apply_index_snapshot(&self, snapshot: HybridIndexSnapshot) {
        use std::sync::atomic::Ordering;

        *self.index.write().unwrap_or_else(|e| e.into_inner()) = snapshot.index;
        *self
            .stored_provenance
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snapshot.stored_provenance;
        *self
            .provenance_mismatch
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snapshot.provenance_mismatch;
        self.last_data_version
            .store(snapshot.data_version, Ordering::Release);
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
        use std::sync::atomic::Ordering;

        let Some(db) = self.db.clone() else {
            return Ok(());
        };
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
        *self
            .active_provenance
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(active);
        self.apply_index_snapshot(snapshot);
        Ok(())
    }

    /// Rebuild the in-memory hybrid index from `episodes.redb` to reclaim
    /// accumulated tombstones from deletions. Returns `true` if compacted.
    pub async fn compact_index(&self) -> Result<bool> {
        let _gate = self.index_write_gate.lock().await;
        self.compact_index_locked().await
    }

    async fn compact_index_locked(&self) -> Result<bool> {
        use std::sync::atomic::Ordering;

        let Some(db) = self.db.clone() else {
            return Ok(false);
        };
        let dim = self.dimension.load(Ordering::Acquire);
        let active_provenance = self
            .active_provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            rebuild_hybrid_index_snapshot(&db, dim, active_provenance.as_ref())
        })
        .await??;
        self.apply_index_snapshot(snapshot);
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
            let mut conn = db.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            // Store episode
            tx.execute(
                "INSERT INTO episodes (id, json) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET json = excluded.json",
                params![episode_id.as_str(), episode_json.as_str()],
            )?;

            // Update cwd index
            let existing_raw: Option<String> = tx
                .query_row(
                    "SELECT ids_json FROM cwd_index WHERE cwd = ?1",
                    params![cwd.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let mut ids: Vec<String> = existing_raw
                .as_deref()
                .map(parse_episode_ids_with_salvage)
                .unwrap_or_default();

            if !ids.contains(&episode_id) {
                ids.push(episode_id);
            }
            let ids_json = serde_json::to_string(&ids)?;
            tx.execute(
                "INSERT INTO cwd_index (cwd, ids_json) VALUES (?1, ?2)
                 ON CONFLICT(cwd) DO UPDATE SET ids_json = excluded.ids_json",
                params![cwd.as_str(), ids_json.as_str()],
            )?;
            tx.commit()?;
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
        tokio::task::spawn_blocking(move || read_episode(&db, &ep_id)).await?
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
            let conn = db.lock();

            // Get episode IDs for this cwd
            let episode_ids: Vec<String> = conn
                .query_row(
                    "SELECT ids_json FROM cwd_index WHERE cwd = ?1",
                    params![cwd_str.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .as_deref()
                .map(parse_episode_ids_with_salvage)
                .unwrap_or_default();

            // Tokenize query consistently (#127): split on non-alphanumeric, filter short tokens
            let terms: Vec<String> = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() >= 2)
                .map(|w| w.to_string())
                .collect();

            // Load and filter episodes
            let mut results: Vec<(Episode, usize)> = Vec::new();
            let mut stmt = conn.prepare("SELECT json FROM episodes WHERE id = ?1")?;

            for id in episode_ids {
                if let Some(json) = stmt
                    .query_row(params![id.as_str()], |row| row.get::<_, String>(0))
                    .optional()?
                {
                    if let Ok(episode) = serde_json::from_str::<Episode>(&json) {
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
                // An episode with no summary has nothing to embed; skip it
                // rather than sending empty text to a provider.
                if episode.summary.trim().is_empty() {
                    continue;
                }
                let width = emb_bytes
                    .and_then(|bytes| bincode::deserialize::<Vec<f32>>(&bytes).ok())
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
        use std::sync::atomic::Ordering;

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
        let embedding_len = embedding.len();
        let emb_bytes = bincode::serialize(&embedding).wrap_err("failed to serialize embedding")?;
        let active_provenance = self
            .active_provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let dim = self.dimension.load(Ordering::Acquire);

        enum WriteOutcome {
            Written,
            ProvenanceMismatch {
                mismatch: EmbeddingProvenanceMismatch,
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
                    drop(tx);
                    Some(mismatch)
                } else {
                    let expected_dim = active_provenance
                        .as_ref()
                        .map(|p| p.dimension)
                        .or_else(|| stored.as_ref().map(|p| p.dimension));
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
                        let json = serde_json::to_string(active)?;
                        tx.execute(
                            "INSERT OR IGNORE INTO metadata (key, value) VALUES (?1, ?2)",
                            params![EMBEDDING_PROVENANCE_KEY, json.as_str()],
                        )?;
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
                // Attach embedding to the existing in-memory index entry.
                match self.index.write() {
                    Ok(mut idx) => {
                        idx.add_embedding(episode_id, &embedding);
                    }
                    Err(e) => warn!("index write lock poisoned, skipping embedding update: {e}"),
                }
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
            let mut conn = db.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let old_json: Option<String> = tx
                .query_row(
                    "SELECT json FROM episodes WHERE id = ?1",
                    params![ep_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let existed = if let Some(old_json) = old_json {
                tx.execute(
                    "DELETE FROM episodes WHERE id = ?1",
                    params![ep_id.as_str()],
                )?;
                // Parse to get the cwd so we can update the cwd index
                if let Ok(episode) = serde_json::from_str::<Episode>(&old_json) {
                    let cwd = episode.working_dir.to_string_lossy().to_string();
                    // Salvage on corrupt JSON (parity with `store`):
                    // defaulting to an empty list here would remove the
                    // whole cwd entry and orphan every other episode
                    // indexed under it.
                    let existing: Option<Vec<String>> = tx
                        .query_row(
                            "SELECT ids_json FROM cwd_index WHERE cwd = ?1",
                            params![cwd.as_str()],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?
                        .as_deref()
                        .map(parse_episode_ids_with_salvage);
                    if let Some(mut ids) = existing {
                        ids.retain(|id| id != &ep_id);
                        if ids.is_empty() {
                            tx.execute(
                                "DELETE FROM cwd_index WHERE cwd = ?1",
                                params![cwd.as_str()],
                            )?;
                        } else {
                            let new_json = serde_json::to_string(&ids)?;
                            tx.execute(
                                "INSERT INTO cwd_index (cwd, ids_json) VALUES (?1, ?2)
                                 ON CONFLICT(cwd) DO UPDATE SET ids_json = excluded.ids_json",
                                params![cwd.as_str(), new_json.as_str()],
                            )?;
                        }
                    }
                }
                true
            } else {
                false
            };
            // Remove embedding
            tx.execute(
                "DELETE FROM embeddings WHERE id = ?1",
                params![ep_id.as_str()],
            )?;
            tx.commit()?;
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
    /// Refresh the in-memory `HybridIndex` when another SQLite WAL connection
    /// (e.g. a sibling `octos gateway` or `octos serve` process) has committed
    /// changes to `episodes.db` since this handle last built or synced its
    /// index. Uses SQLite's O(1) `PRAGMA data_version` so local-only queries
    /// incur zero rebuilds.
    async fn sync_index_if_external_writes(&self) -> Result<()> {
        use std::sync::atomic::Ordering;

        let Some(db) = self.db.clone() else {
            return Ok(());
        };
        let observed = self.last_data_version.load(Ordering::Acquire);
        let db_check = Arc::clone(&db);
        let current = tokio::task::spawn_blocking(move || sqlite_data_version(&db_check))
            .await
            .wrap_err("join data_version check")??;
        if current == observed {
            return Ok(());
        }

        let _gate = self.index_write_gate.lock().await;
        // Double-check after acquiring the write gate in case a sibling task
        // already refreshed the index for this version.
        if current == self.last_data_version.load(Ordering::Acquire) {
            return Ok(());
        }
        let dimension = self.dimension.load(Ordering::Acquire);
        let active_provenance = self
            .active_provenance
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let had_mismatch = self.provenance_mismatch().is_some();
        let snapshot = tokio::task::spawn_blocking(move || -> Result<HybridIndexSnapshot> {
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

    pub async fn find_relevant_hybrid_scored_filtered(
        &self,
        query: &str,
        query_embedding: Option<Vec<f32>>,
        limit: usize,
        min_best_modality: Option<f32>,
        exclude_conversation: bool,
    ) -> Result<Vec<(Episode, HybridScore)>> {
        self.sync_index_if_external_writes().await?;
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
            let conn = db.lock();
            let mut stmt = conn.prepare("SELECT json FROM episodes WHERE id = ?1")?;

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
                if let Some(json) = stmt
                    .query_row(params![id.as_str()], |row| row.get::<_, String>(0))
                    .optional()?
                {
                    if let Ok(episode) = serde_json::from_str::<Episode>(&json) {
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

    #[tokio::test]
    async fn t22_episode_store_migrates_legacy_redb_to_sqlite_wal_and_creates_bak() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join(LEGACY_REDB_FILENAME);
        let prov = EmbeddingProvenance::new("openai", "text-embedding-3-small", 4);
        let ep = make_episode("legacy-ep-1", "migrated legacy episode from redb");
        let ep_json = serde_json::to_string(&ep).unwrap();
        let cwd_str = ep.working_dir.to_string_lossy().to_string();
        let emb_bytes = bincode::serialize(&vec![0.5f32, 0.5, 0.5, 0.5]).unwrap();
        let prov_json = serde_json::to_string(&prov).unwrap();

        // Populate a genuine legacy `episodes.redb` file.
        {
            let redb = RedbDatabase::create(&legacy_path).unwrap();
            let wtx = redb.begin_write().unwrap();
            {
                let mut t = wtx.open_table(EPISODES_TABLE).unwrap();
                t.insert(ep.id.as_str(), ep_json.as_str()).unwrap();
                let mut c = wtx.open_table(CWD_INDEX_TABLE).unwrap();
                let ids_json = serde_json::to_string(&vec![ep.id.as_str()]).unwrap();
                c.insert(cwd_str.as_str(), ids_json.as_str()).unwrap();
                let mut e = wtx.open_table(EMBEDDINGS_TABLE).unwrap();
                e.insert(ep.id.as_str(), emb_bytes.as_slice()).unwrap();
                let mut m = wtx.open_table(METADATA_TABLE).unwrap();
                m.insert(EMBEDDING_PROVENANCE_KEY, prov_json.as_str())
                    .unwrap();
            }
            wtx.commit().unwrap();
        }
        assert!(legacy_path.exists());

        // Open EpisodeStore — must migrate automatically into WAL `episodes.db`
        // and rename `episodes.redb` -> `episodes.redb.bak`.
        let store = EpisodeStore::open_with_provenance(dir.path(), prov.clone())
            .await
            .unwrap();
        assert!(!store.is_degraded());
        assert!(dir.path().join(SQLITE_DB_FILENAME).exists());
        assert!(
            !legacy_path.exists(),
            "legacy episodes.redb must be moved to .bak"
        );
        assert!(
            dir.path().join(LEGACY_REDB_BAK_FILENAME).exists(),
            "legacy episodes.redb.bak backup must be preserved"
        );
        assert_eq!(store.stored_embedding_provenance(), Some(prov));
        assert_eq!(store.vector_coverage().vectorized, 1);
        let fetched = store
            .get_by_id("legacy-ep-1")
            .await
            .unwrap()
            .expect("migrated episode must be readable");
        assert_eq!(fetched.summary, "migrated legacy episode from redb");

        // Verify SQLite WAL mode is enabled.
        let conn = Connection::open(dir.path().join(SQLITE_DB_FILENAME)).unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    #[tokio::test]
    async fn t22_episode_store_sqlite_wal_allows_concurrent_handles_without_degrading() {
        let dir = tempfile::tempdir().unwrap();
        // Simulate `octos serve` + `octos gateway` opening the same data_dir concurrently.
        let serve_store = EpisodeStore::open_with_dimension(dir.path(), 4)
            .await
            .unwrap();
        let gateway_store = EpisodeStore::open_or_degraded_with_dimension(dir.path(), 4)
            .await
            .unwrap();

        assert!(!serve_store.is_degraded());
        assert!(
            !gateway_store.is_degraded(),
            "SQLite WAL must allow concurrent gateway handle without silent degraded mode"
        );

        let ep = make_episode("gw-ep-1", "written by gateway while serve holds store");
        gateway_store.store(ep).await.unwrap();

        // Visible immediately from the concurrent serve handle via WAL both on
        // direct lookup (`get_by_id`) and hybrid recall (`find_relevant_hybrid`).
        let loaded = serve_store
            .get_by_id("gw-ep-1")
            .await
            .unwrap()
            .expect("episode written by concurrent handle must be visible");
        assert_eq!(loaded.summary, "written by gateway while serve holds store");

        let recalled = serve_store
            .find_relevant_hybrid("written by gateway while serve holds store", None, 5)
            .await
            .unwrap();
        assert!(
            recalled.iter().any(|e| e.id == "gw-ep-1"),
            "concurrent handle writes must be visible to hybrid recall, got: {:?}",
            recalled.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn m4_codex_locked_legacy_redb_returns_retryable_error_without_stranding_episodes() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join(LEGACY_REDB_FILENAME);

        // Hold legacy episodes.redb open as if an older binary is still running.
        let legacy_db = RedbDatabase::create(&legacy_path).unwrap();
        {
            let ep = make_episode("stranded-check-1", "must never be stranded during cutover");
            let json = serde_json::to_string(&ep).unwrap();
            let wtx = legacy_db.begin_write().unwrap();
            {
                let mut t = wtx.open_table(EPISODES_TABLE).unwrap();
                t.insert(ep.id.as_str(), json.as_str()).unwrap();
            }
            wtx.commit().unwrap();
        }

        // Opening EpisodeStore while legacy redb is locked must fail with a
        // retryable lock error rather than opening an empty SQLite DB.
        let err = EpisodeStore::open_with_dimension(dir.path(), 4)
            .await
            .err()
            .expect("open while legacy redb is locked must fail");
        assert!(
            is_episode_store_locked(&err),
            "expected EpisodeStoreLocked error, got: {err:#}"
        );

        // Once the legacy process releases episodes.redb, reopening migrates
        // every legacy episode cleanly.
        drop(legacy_db);
        let store = EpisodeStore::open_with_dimension(dir.path(), 4)
            .await
            .unwrap();
        let migrated = store
            .get_by_id("stranded-check-1")
            .await
            .unwrap()
            .expect("legacy episode must be migrated once lock clears");
        assert_eq!(migrated.summary, "must never be stranded during cutover");
    }

    #[tokio::test]
    async fn polish_wal_multi_handle_same_dimension_reindex_preserves_provenance_safety() {
        let dir = tempfile::tempdir().unwrap();
        let prov_a = EmbeddingProvenance::new("openai", "text-embedding-model-a", 4);
        let prov_b = EmbeddingProvenance::new("voyage", "voyage-model-b", 4);

        // Two handles opened with model A (same 4-d space) before handle B reindexes.
        let handle_a_reader = EpisodeStore::open_with_provenance(dir.path(), prov_a.clone())
            .await
            .unwrap();
        let handle_a_writer = EpisodeStore::open_with_provenance(dir.path(), prov_a.clone())
            .await
            .unwrap();

        handle_a_reader
            .store(make_episode("ep-1", "wal provenance alpha topic"))
            .await
            .unwrap();
        handle_a_reader
            .store_embedding("ep-1", vec![1.0, 0.0, 0.0, 0.0])
            .await
            .unwrap();
        assert!(handle_a_reader.provenance_mismatch().is_none());
        assert_eq!(handle_a_reader.vector_coverage().vectorized, 1);

        // Handle B opens with same-dimension model B, reindexes provenance, and stores B vectors.
        let handle_b = EpisodeStore::open_with_provenance(dir.path(), prov_b.clone())
            .await
            .unwrap();
        assert!(handle_b.provenance_mismatch().is_some());
        handle_b
            .reset_embedding_provenance(prov_b.clone())
            .await
            .unwrap();
        handle_b
            .store_embedding("ep-1", vec![0.0, 1.0, 0.0, 0.0])
            .await
            .unwrap();
        handle_b
            .store(make_episode("ep-2", "wal provenance beta topic"))
            .await
            .unwrap();
        handle_b
            .store_embedding("ep-2", vec![0.0, 0.0, 1.0, 0.0])
            .await
            .unwrap();

        // 1. Read-refresh path: handle A sees PRAGMA data_version change, reloads
        //    provenance + episodes from one SQLite snapshot, flags mismatch, and
        //    keeps its HNSW index free of model B's incompatible vectors.
        let scored = handle_a_reader
            .find_relevant_hybrid_scored(
                "wal provenance beta topic",
                Some(vec![0.0, 0.0, 1.0, 0.0]),
                5,
            )
            .await
            .unwrap();
        let mismatch_a = handle_a_reader
            .provenance_mismatch()
            .expect("handle A must detect external same-dimension reindex on WAL refresh");
        assert_eq!(mismatch_a.stored, prov_b);
        assert_eq!(mismatch_a.active, prov_a);
        assert_eq!(
            handle_a_reader.stored_embedding_provenance(),
            Some(prov_b.clone())
        );
        assert_eq!(
            handle_a_reader.vector_coverage().vectorized,
            0,
            "handle A must NOT load model B's vectors into its model-A index"
        );
        assert!(
            scored.iter().any(|(ep, _)| ep.id == "ep-2"),
            "BM25 search must still see externally written episodes"
        );
        assert!(
            scored.iter().all(|(_, s)| s.vector == 0.0),
            "handle A must score with BM25 only (zero vector mixing) after external reindex"
        );

        // 2. Write path: handle_a_writer has NOT refreshed yet, and attempts to
        //    write a model-A vector. Validation inside the SQLite write transaction
        //    must reject it without corrupting `embeddings`.
        handle_a_writer
            .store(make_episode("ep-3", "written by stale handle A"))
            .await
            .unwrap();
        let write_err = handle_a_writer
            .store_embedding("ep-3", vec![1.0, 0.0, 0.0, 0.0])
            .await
            .expect_err(
                "stale handle A must be refused from writing model-A vectors into model-B DB",
            );
        assert!(
            write_err.to_string().contains("provenance mismatch"),
            "unexpected error message: {write_err:#}"
        );
        assert_eq!(
            handle_a_writer.provenance_mismatch().map(|m| m.stored),
            Some(prov_b.clone())
        );
        assert_eq!(handle_a_writer.vector_coverage().vectorized, 0);

        // Verify SQLite `embeddings` table has NO row for `ep-3` and still holds
        // handle B's vectors for `ep-1` and `ep-2`.
        let conn = Connection::open(dir.path().join(SQLITE_DB_FILENAME)).unwrap();
        let ep3_emb: Option<Vec<u8>> = conn
            .query_row(
                "SELECT data FROM embeddings WHERE id = ?1",
                params!["ep-3"],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(
            ep3_emb.is_none(),
            "rejected stale-provenance vector must not be persisted in SQLite"
        );
        let ep1_emb: Vec<u8> = conn
            .query_row(
                "SELECT data FROM embeddings WHERE id = ?1",
                params!["ep-1"],
                |row| row.get(0),
            )
            .unwrap();
        let ep1_vec: Vec<f32> = bincode::deserialize(&ep1_emb).unwrap();
        assert_eq!(ep1_vec, vec![0.0, 1.0, 0.0, 0.0]);
    }
}

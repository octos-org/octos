//! Transactional SQLite WAL key-value storage backing [`super::FleetKernelStore`],
//! with automatic one-shot migration from legacy `fleet-kernel.redb` to
//! `fleet-kernel.db` (+ `fleet-kernel.redb.bak` backup).

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use eyre::{Result, WrapErr};
use redb::{Database as RedbDatabase, ReadableTable, TableDefinition as RedbTableDefinition};
use rusqlite::{Connection, OptionalExtension, params};
use tracing::{info, warn};

/// Table descriptor naming one of the six fleet kernel SQLite tables.
#[derive(Debug, Clone, Copy)]
pub(super) struct KvTableDef(pub(super) &'static str);

const ALL_TABLES: &[&str] = &[
    "fleets",
    "fleet_children",
    "attempts",
    "plans",
    "decision_log",
    "outbox",
];

const MIGRATED_FROM_REDB_KEY: &str = "migrated_from_redb";
pub(super) const LEGACY_REDB_FILENAME: &str = "fleet-kernel.redb";
pub(super) const LEGACY_REDB_BAK_FILENAME: &str = "fleet-kernel.redb.bak";

/// Owned string value matching the `.value() -> &str` accessor shape used by
/// the fleet kernel CAS transactions.
pub(super) struct KvValue(String);

impl KvValue {
    #[inline]
    pub(super) fn value(&self) -> &str {
        &self.0
    }
}

/// Thread-safe handle to the SQLite WAL fleet kernel database.
pub(super) struct SqliteKvDatabase {
    conn: StdMutex<Connection>,
    path: PathBuf,
}

impl fmt::Debug for SqliteKvDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteKvDatabase")
            .field("path", &self.path)
            .finish()
    }
}

impl SqliteKvDatabase {
    pub(super) fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path)
            .wrap_err_with(|| format!("open fleet-kernel SQLite db at {}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .wrap_err("configure fleet-kernel SQLite busy_timeout")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .wrap_err("enable fleet-kernel SQLite WAL mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .wrap_err("set fleet-kernel SQLite synchronous=NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS fleets (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS fleet_children (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS attempts (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS plans (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS decision_log (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS outbox (k TEXT PRIMARY KEY, v TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS fleet_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .wrap_err("initialize fleet-kernel SQLite schema")?;

        let db = Self {
            conn: StdMutex::new(conn),
            path: db_path.to_path_buf(),
        };
        if let Some(dir) = db_path.parent() {
            migrate_legacy_redb_if_needed(&db, dir)?;
        }
        Ok(db)
    }

    pub(super) fn begin_write(&self) -> Result<SqliteWriteTxn<'_>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .execute_batch("BEGIN IMMEDIATE")
            .wrap_err("begin SQLite write transaction")?;
        Ok(SqliteWriteTxn {
            guard,
            committed: false,
        })
    }

    pub(super) fn begin_read(&self) -> Result<SqliteReadTxn<'_>> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .execute_batch("BEGIN DEFERRED")
            .wrap_err("begin SQLite read transaction")?;
        Ok(SqliteReadTxn { guard })
    }
}

pub(super) struct SqliteWriteTxn<'a> {
    guard: MutexGuard<'a, Connection>,
    committed: bool,
}

impl SqliteWriteTxn<'_> {
    pub(super) fn open_table(&self, def: KvTableDef) -> Result<SqliteTable<'_>> {
        Ok(SqliteTable {
            conn: &self.guard,
            table: def.0,
        })
    }

    pub(super) fn commit(mut self) -> Result<()> {
        self.guard
            .execute_batch("COMMIT")
            .wrap_err("commit SQLite write transaction")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for SqliteWriteTxn<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.guard.execute_batch("ROLLBACK");
        }
    }
}

pub(super) struct SqliteReadTxn<'a> {
    guard: MutexGuard<'a, Connection>,
}

impl SqliteReadTxn<'_> {
    pub(super) fn open_table(&self, def: KvTableDef) -> Result<SqliteTable<'_>> {
        Ok(SqliteTable {
            conn: &self.guard,
            table: def.0,
        })
    }
}

impl Drop for SqliteReadTxn<'_> {
    fn drop(&mut self) {
        let _ = self.guard.execute_batch("ROLLBACK");
    }
}

pub(super) struct SqliteTable<'a> {
    conn: &'a Connection,
    table: &'static str,
}

impl SqliteTable<'_> {
    pub(super) fn get(&self, key: &str) -> Result<Option<KvValue>> {
        let sql = format!("SELECT v FROM {} WHERE k = ?1", self.table);
        let val: Option<String> = self
            .conn
            .query_row(&sql, params![key], |row| row.get(0))
            .optional()
            .wrap_err_with(|| format!("select from {}", self.table))?;
        Ok(val.map(KvValue))
    }

    pub(super) fn insert(&mut self, key: &str, value: &str) -> Result<()> {
        let sql = format!(
            "INSERT INTO {} (k, v) VALUES (?1, ?2)
             ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            self.table
        );
        self.conn
            .execute(&sql, params![key, value])
            .wrap_err_with(|| format!("upsert into {}", self.table))?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(super) fn remove(&mut self, key: &str) -> Result<Option<KvValue>> {
        let existing = self.get(key)?;
        if existing.is_some() {
            let sql = format!("DELETE FROM {} WHERE k = ?1", self.table);
            self.conn
                .execute(&sql, params![key])
                .wrap_err_with(|| format!("delete from {}", self.table))?;
        }
        Ok(existing)
    }

    pub(super) fn iter(&self) -> Result<std::vec::IntoIter<Result<(KvValue, KvValue)>>> {
        let sql = format!("SELECT k, v FROM {} ORDER BY k ASC", self.table);
        let mut stmt = self
            .conn
            .prepare(&sql)
            .wrap_err_with(|| format!("prepare iter on {}", self.table))?;
        let mut rows = stmt.query([])?;
        let mut entries: Vec<Result<(KvValue, KvValue)>> = Vec::new();
        while let Some(row) = rows.next()? {
            let k: String = row.get(0)?;
            let v: String = row.get(1)?;
            entries.push(Ok((KvValue(k), KvValue(v))));
        }
        Ok(entries.into_iter())
    }

    pub(super) fn last(&self) -> Result<Option<(KvValue, KvValue)>> {
        let sql = format!("SELECT k, v FROM {} ORDER BY k DESC LIMIT 1", self.table);
        let pair: Option<(String, String)> = self
            .conn
            .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .wrap_err_with(|| format!("select last from {}", self.table))?;
        Ok(pair.map(|(k, v)| (KvValue(k), KvValue(v))))
    }
}

/// One-shot migration from legacy `fleet-kernel.redb` into SQLite WAL
/// `fleet-kernel.db`, renaming the migrated `.redb` file to `.redb.bak`.
fn migrate_legacy_redb_if_needed(db: &SqliteKvDatabase, dir: &Path) -> Result<()> {
    let legacy_path = dir.join(LEGACY_REDB_FILENAME);
    if !legacy_path.exists() {
        return Ok(());
    }

    let should_migrate = {
        let guard = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        let migrated: Option<String> = guard
            .query_row(
                "SELECT v FROM fleet_meta WHERE k = ?1",
                params![MIGRATED_FROM_REDB_KEY],
                |row| row.get(0),
            )
            .optional()?;
        let fleet_count: i64 =
            guard.query_row("SELECT COUNT(*) FROM fleets", [], |row| row.get(0))?;
        migrated.is_none() && fleet_count == 0
    };
    if !should_migrate {
        return Ok(());
    }

    let legacy_db = match RedbDatabase::open(&legacy_path) {
        Ok(db) => db,
        Err(redb::DatabaseError::DatabaseAlreadyOpen) => {
            warn!(
                path = %legacy_path.display(),
                "legacy fleet-kernel.redb is locked by another process; skipping migration on this open"
            );
            return Ok(());
        }
        Err(err) => {
            return Err(eyre::Report::new(err).wrap_err(format!(
                "open legacy redb fleet-kernel at {} for SQLite WAL migration",
                legacy_path.display()
            )));
        }
    };

    let mut copied: Vec<(&'static str, Vec<(String, String)>)> =
        Vec::with_capacity(ALL_TABLES.len());
    {
        let rtx = legacy_db.begin_read()?;
        for &table_name in ALL_TABLES {
            let def: RedbTableDefinition<&str, &str> = RedbTableDefinition::new(table_name);
            let mut rows = Vec::new();
            if let Ok(table) = rtx.open_table(def) {
                for entry in table.iter()? {
                    let (k, v) = entry?;
                    rows.push((k.value().to_string(), v.value().to_string()));
                }
            }
            copied.push((table_name, rows));
        }
    }
    drop(legacy_db);

    {
        let mut guard = db.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for (table_name, rows) in &copied {
            let sql = format!("INSERT OR IGNORE INTO {table_name} (k, v) VALUES (?1, ?2)");
            let mut stmt = tx.prepare(&sql)?;
            for (k, v) in rows {
                stmt.execute(params![k, v])?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO fleet_meta (k, v) VALUES (?1, ?2)",
            params![MIGRATED_FROM_REDB_KEY, "1"],
        )?;
        tx.commit()?;
    }

    let bak_path = dir.join(LEGACY_REDB_BAK_FILENAME);
    if !bak_path.exists() {
        match std::fs::rename(&legacy_path, &bak_path) {
            Ok(()) => {
                info!(
                    from = %legacy_path.display(),
                    to = %bak_path.display(),
                    "migrated legacy fleet-kernel.redb to SQLite WAL fleet-kernel.db"
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                warn!(
                    from = %legacy_path.display(),
                    to = %bak_path.display(),
                    error = %err,
                    "migrated fleet kernel to SQLite WAL but failed to rename fleet-kernel.redb to .bak"
                );
            }
        }
    }
    Ok(())
}

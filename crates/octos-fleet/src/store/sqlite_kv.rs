//! Transactional SQLite WAL key-value storage backing [`super::FleetKernelStore`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex as StdMutex, MutexGuard};
use std::time::Duration;

use eyre::{Result, WrapErr};
use rusqlite::{Connection, OptionalExtension, params};

/// Table descriptor naming one of the six fleet kernel SQLite tables.
#[derive(Debug, Clone, Copy)]
pub(super) struct KvTableDef(pub(super) &'static str);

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
             CREATE TABLE IF NOT EXISTS outbox (k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )
        .wrap_err("initialize fleet-kernel SQLite schema")?;

        Ok(Self {
            conn: StdMutex::new(conn),
            path: db_path.to_path_buf(),
        })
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

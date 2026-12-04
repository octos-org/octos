//! Authentication and persistence for immutable snapshot grants. Bearer secrets are never stored.
//! All mutations and public read admission use an immediate transaction, including
//! across processes opening the same private installation store.
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use eyre::{Result, WrapErr, bail, ensure, eyre};
use octos_ui_protocol::snapshot_shares::{CreateParams, Share, Snapshot, Source};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub struct Limits {
    pub default_lifetime: TimeDelta,
    pub max_lifetime: TimeDelta,
    pub per_owner: usize,
    pub snapshot_bytes: usize,
    pub total_bytes: usize,
    /// Bounds active grants and retained operation IDs.
    pub max_records: usize,
    /// Retain operation IDs for this window after expiry or revocation.
    pub retired_operation_retention: TimeDelta,
}

pub struct Store {
    connection: Mutex<Connection>,
    limits: Limits,
}

pub struct Created {
    pub share: Share,
    /// Available only to the transaction that first committed the immutable copy.
    pub token: Option<String>,
}

const ROW: &str = "id, kind, label, created, expiry, revoked_at";

fn share(row: &Row<'_>, now: i64) -> rusqlite::Result<Share> {
    fn date(row: &Row<'_>, i: usize) -> rusqlite::Result<DateTime<Utc>> {
        let time = row.get(i)?;
        DateTime::from_timestamp_millis(time)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(i, time))
    }
    let expires_at = date(row, 4)?;
    let state = if row.get::<_, Option<i64>>(5)?.is_some() {
        "revoked"
    } else if expires_at.timestamp_millis() <= now {
        "expired"
    } else {
        "active"
    };
    Ok(Share {
        share_id: row.get(0)?,
        kind: row.get(1)?,
        label: row.get(2)?,
        created_at: date(row, 3)?,
        expires_at,
        state,
    })
}

impl Store {
    /// The caller supplies an owner-only directory. Open an existing file without
    /// following symlinks and restrict permissions before writing the first byte.
    pub fn open(private_dir: &Path, limits: Limits) -> Result<Self> {
        ensure!(
            limits.default_lifetime > TimeDelta::zero()
                && limits.max_lifetime >= limits.default_lifetime
                && limits.per_owner > 0
                && limits.snapshot_bytes > 0
                && limits.total_bytes >= limits.snapshot_bytes
                && limits.max_records >= limits.per_owner
                && limits.retired_operation_retention.num_milliseconds() > 0,
            "invalid share limits"
        );
        let path = private_dir.join("snapshots.sqlite");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            ensure!(
                private_dir.symlink_metadata()?.is_dir()
                    && private_dir.metadata()?.permissions().mode() & 0o077 == 0,
                "snapshot directory must be private"
            );
            options.mode(0o600);
        }
        if let Err(err) = options.open(&path)
            && err.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(err).wrap_err("prepare snapshot database");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = path.symlink_metadata()?;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                "snapshot database must be a private regular file"
            );
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch("PRAGMA secure_delete=ON;
            CREATE TABLE IF NOT EXISTS share_settings (id INTEGER PRIMARY KEY CHECK (id=1), enabled BOOLEAN NOT NULL);
            INSERT OR IGNORE INTO share_settings VALUES (1,0);
            CREATE TABLE IF NOT EXISTS shares (
                id TEXT PRIMARY KEY, owner TEXT NOT NULL, operation TEXT NOT NULL, fingerprint BLOB NOT NULL,
                session TEXT NOT NULL, kind TEXT NOT NULL, label TEXT NOT NULL, created INTEGER NOT NULL,
                expiry INTEGER NOT NULL, revoked_at INTEGER, digest BLOB UNIQUE, body BLOB,
                UNIQUE(owner, operation));
            CREATE INDEX IF NOT EXISTS shares_owner_page ON shares(owner,created DESC,id DESC);
            CREATE INDEX IF NOT EXISTS shares_session ON shares(owner,session);")?;
        Ok(Self {
            connection: Mutex::new(db),
            limits,
        })
    }

    fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut db = self
            .connection
            .lock()
            .map_err(|_| eyre!("snapshot store unavailable"))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// The caller holds the authorized source until commit. Capture receives the
    /// remaining public byte budget, including the JSON and base64 representation.
    pub fn create(
        &self,
        owner: &str,
        req: &CreateParams,
        capture: impl FnOnce(usize) -> Result<(String, Snapshot)>,
    ) -> Result<Created> {
        let fingerprint = Sha256::digest(serde_json::to_vec(req)?);
        let operation = req.operation_id.to_string();
        self.transaction(|tx| {
            let now = Utc::now();
            let stamp = now.timestamp_millis();
            let enabled: bool = tx.query_row("SELECT enabled FROM share_settings WHERE id=1", [], |r| r.get(0))?;
            ensure!(enabled, "snapshot sharing disabled");
            let retention_cutoff = now.checked_sub_signed(self.limits.retired_operation_retention)
                .ok_or_else(|| eyre!("invalid retired operation retention"))?;
            tx.execute(
                "DELETE FROM shares WHERE COALESCE(revoked_at, expiry) <= ?",
                [retention_cutoff.timestamp_millis()],
            )?;
            let existing = tx.query_row(
                &format!("SELECT {ROW}, fingerprint FROM shares WHERE owner=? AND operation=?"),
                params![owner, operation],
                |r| Ok((r.get::<_, Vec<u8>>(6)?, share(r, stamp)?)),
            ).optional()?;
            if let Some((stored, row)) = existing {
                ensure!(stored.as_slice() == &fingerprint[..], "operation ID belongs to a different request");
                return Ok(Created { share: row, token: None });
            }
            let max_expiry = now.checked_add_signed(self.limits.max_lifetime)
                .ok_or_else(|| eyre!("invalid maximum share lifetime"))?;
            let expiry = req.expires_at.unwrap_or(now + self.limits.default_lifetime);
            ensure!(expiry.timestamp_millis() > stamp && expiry <= max_expiry, "invalid share expiry");
            tx.execute("UPDATE shares SET body=NULL, digest=NULL WHERE expiry<=? AND body IS NOT NULL", [stamp])?;
            let (records, used, active): (usize, usize, usize) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(body)),0),
                    COUNT(CASE WHEN owner=? AND body IS NOT NULL THEN 1 END) FROM shares",
                [owner],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            ensure!(records < self.limits.max_records && active < self.limits.per_owner, "share quota reached");
            let budget = self.limits.total_bytes.saturating_sub(used).min(self.limits.snapshot_bytes);
            ensure!(budget > 0, "share storage is full");
            let (label, snapshot) = capture(budget)?;
            ensure!(label.len() <= 1024 && !label.is_empty(), "invalid share label");
            let kind = match (&req.source, &snapshot) {
                (Source::Conversation, Snapshot::Conversation { .. }) => "conversation",
                (Source::Artifact { .. }, Snapshot::Artifact { .. }) => "artifact",
                _ => bail!("snapshot source mismatch"),
            };
            let mut bytes = BoundedBytes { bytes: Vec::new(), limit: budget };
            serde_json::to_writer(&mut bytes, &snapshot)?;
            let id = Uuid::new_v4().to_string();
            let mut secret = [0u8; 32];
            getrandom::getrandom(&mut secret).map_err(|_| eyre!("share randomness unavailable"))?;
            let digest = Sha256::digest(secret);
            tx.execute(
                "INSERT INTO shares (id,owner,operation,fingerprint,session,kind,label,created,expiry,digest,body)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?)",
                params![id, owner, operation, &fingerprint[..], req.session_id, kind,
                    label, stamp, expiry.timestamp_millis(), &digest[..], bytes.bytes],
            )?;
            let share = tx.query_row(&format!("SELECT {ROW} FROM shares WHERE id=?"), [id], |r| share(r, stamp))?;
            Ok(Created { share, token: Some(URL_SAFE_NO_PAD.encode(secret)) })
        })
    }

    /// A cursor is the last returned ID. Look up its immutable ordering pair
    /// under this owner. A purged or foreign cursor never advances the page.
    pub fn list(&self, owner: &str, cursor: Option<&str>) -> Result<(Vec<Share>, Option<String>)> {
        const PAGE: usize = 50;
        self.transaction(|tx| {
            let (created, id) = match cursor {
                Some(id) => (
                    tx.query_row(
                        "SELECT created FROM shares WHERE owner=? AND id=?",
                        params![owner, id],
                        |r| r.get(0),
                    )?,
                    id,
                ),
                None => (i64::MAX, ""),
            };
            let now = Utc::now().timestamp_millis();
            let mut stmt = tx.prepare(&format!(
                "SELECT {ROW} FROM shares WHERE owner=? AND (created,id)<(?,?)
                ORDER BY created DESC,id DESC LIMIT ?"
            ))?;
            let mut rows = stmt
                .query_map(params![owner, created, id, PAGE + 1], |r| share(r, now))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let cursor = if rows.len() > PAGE {
                rows.truncate(PAGE);
                rows.last().map(|r| r.share_id.clone())
            } else {
                None
            };
            Ok((rows, cursor))
        })
    }

    pub fn revoke(&self, owner: &str, id: &str) -> Result<bool> {
        self.transaction(|tx| {
            Ok(tx.execute(
                "UPDATE shares SET revoked_at=COALESCE(revoked_at, MIN(expiry, ?)), digest=NULL, body=NULL
                 WHERE owner=? AND id=?",
                params![Utc::now().timestamp_millis(), owner, id],
            )? == 1)
        })
    }

    /// Erase all active copies on transition to disabled, including on startup
    /// with an existing database. Re-enabling cannot revive a prior secret.
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        self.transaction(|tx| {
            tx.execute("UPDATE share_settings SET enabled=? WHERE id=1", [enabled])?;
            if enabled {
                return Ok(());
            }
            tx.execute(
                "UPDATE shares SET revoked_at=MIN(expiry, ?), digest=NULL, body=NULL
                 WHERE revoked_at IS NULL",
                [Utc::now().timestamp_millis()],
            )?;
            Ok(())
        })
    }

    /// Check the source and owner still exist before admitting a public read.
    /// Session/owner deletion must additionally retire matching grants permanently.
    pub fn read(
        &self,
        token: &str,
        authorized: impl FnOnce(&str, &str) -> Result<bool>,
    ) -> Result<Option<Vec<u8>>> {
        let mut secret = [0u8; 32];
        if token.len() != 43
            || URL_SAFE_NO_PAD
                .decode_slice(token.as_bytes(), &mut secret)
                .ok()
                != Some(32)
        {
            return Ok(None);
        }
        let digest = Sha256::digest(secret);
        self.transaction(|tx| {
            let Some((id, owner, session)) = tx
                .query_row(
                    "SELECT id,owner,session FROM shares WHERE digest=? AND revoked_at IS NULL AND expiry>?",
                    params![&digest[..], Utc::now().timestamp_millis()],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            if !authorized(&owner, &session)? {
                return Ok(None);
            }
            Ok(tx
                .query_row(
                    "SELECT body FROM shares WHERE id=? AND expiry>?",
                    params![id, Utc::now().timestamp_millis()],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    pub fn retire_source(&self, owner: &str, session: Option<&str>) -> Result<()> {
        self.transaction(|tx| {
            tx.execute(
                "UPDATE shares SET revoked_at=MIN(expiry, ?), digest=NULL, body=NULL
                 WHERE revoked_at IS NULL AND owner=? AND (? IS NULL OR session=?)",
                params![Utc::now().timestamp_millis(), owner, session, session],
            )?;
            Ok(())
        })
    }
}

struct BoundedBytes {
    bytes: Vec<u8>,
    limit: usize,
}

impl std::io::Write for BoundedBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(std::io::Error::other("snapshot exceeds the byte limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

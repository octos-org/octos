//! Persistent workspace rules. The server supplies the authenticated workspace
//! binding and accepts mutations only after checking its short-lived preview.
use eyre::{Result, ensure};
use octos_core::resource_rules::{Decision, Operation, ResourceRule, Selector};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const FILE: &str = "resource-rules.sqlite";
pub struct Rules(PathBuf);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub rule: ResourceRule,
    pub revision: u64,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Source {
    Settings,
    Approval(Uuid),
}

#[derive(Default, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub managed: bool,
    pub revision: u64,
    pub rules: BTreeMap<Uuid, Entry>,
}

impl Policy {
    /// Resource policy is an input to the executor's decision. Existing hard
    /// restrictions and mandatory one-time approvals are applied separately.
    pub fn matching_decision(&self, operation: Operation, effect: &Selector) -> Option<Decision> {
        if !self.managed {
            return None;
        }
        self.rules
            .values()
            .filter(|entry| {
                entry.rule.operation == operation && entry.rule.selector.contains(effect)
            })
            .map(|entry| entry.rule.decision)
            .max()
    }

    pub fn overlaps<'a>(
        &'a self,
        proposed: &'a ResourceRule,
        replacing: Option<Uuid>,
    ) -> impl Iterator<Item = (&'a Uuid, &'a Entry)> {
        self.rules
            .iter()
            .filter(move |(id, entry)| Some(**id) != replacing && entry.rule.overlaps(proposed))
    }
}

#[derive(Clone)]
pub enum Change {
    Create(ResourceRule, Source),
    Update(Uuid, ResourceRule),
    Delete(Uuid),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Create,
    Update,
    Delete,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Applied {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_request: Option<(String, Uuid)>,
    pub rule_id: Uuid,
    pub revision: u64,
    pub action: Action,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Conflict {
    Revision,
    IdempotencyKey,
    RuleMissing,
    Unmanaged,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    preview: Uuid,
    expected_revision: u64,
    applied_at: chrono::DateTime<chrono::Utc>,
    applied: Applied,
}

fn previous(saved: &[u8], revision: u64, preview: Uuid) -> Result<Result<Applied, Conflict>> {
    let saved: Saved = serde_json::from_slice(saved)?;
    Ok(
        if saved.preview == preview && saved.expected_revision == revision {
            Ok(saved.applied)
        } else {
            Err(Conflict::IdempotencyKey)
        },
    )
}

fn next_revision(value: u64) -> Result<u64> {
    value
        .checked_add(1)
        .ok_or_else(|| eyre::eyre!("exhausted policy revision"))
}

fn read_policy(db: &Connection, key: &str) -> Result<Policy> {
    let bytes = db
        .query_row("SELECT body FROM policies WHERE workspace=?1", [key], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        .optional()?;
    Ok(match bytes {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => Policy::default(),
    })
}

fn write_policy(db: &Connection, key: &str, policy: &Policy) -> Result<()> {
    db.execute(
        "INSERT INTO policies(workspace,body) VALUES (?1,?2)
        ON CONFLICT(workspace) DO UPDATE SET body=excluded.body",
        params![key, serde_json::to_vec(policy)?],
    )?;
    Ok(())
}

fn prior(
    db: &Connection,
    workspace: &str,
    key: &str,
    revision: u64,
    token: Uuid,
) -> Result<Option<Result<Applied, Conflict>>> {
    let bytes = db
        .query_row(
            "SELECT body FROM changes WHERE workspace=?1 AND key=?2",
            [workspace, key],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    bytes
        .map(|bytes| previous(&bytes, revision, token))
        .transpose()
}

fn managed_at(db: &Connection, root: &Path) -> Result<Option<(String, Policy)>> {
    let mut stmt = db.prepare("SELECT workspace, body FROM policies WHERE json_valid(workspace)
            AND json_extract(workspace,'$[1]')=?1 AND json_extract(CAST(body AS TEXT),'$.managed')=1 LIMIT 2")?;
    let mut rows = stmt.query([root
        .to_str()
        .ok_or_else(|| eyre::eyre!("invalid workspace path"))?])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let key = row.get(0)?;
    let policy = serde_json::from_slice(&row.get::<_, Vec<u8>>(1)?)?;
    ensure!(
        rows.next()?.is_none(),
        "workspace has multiple managed bindings"
    );
    Ok(Some((key, policy)))
}

impl Rules {
    /// A read or preview must never initialize durable policy.
    pub fn existing(private_dir: &Path) -> Result<Option<Self>> {
        let path = private_dir.join(FILE);
        match path.symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "expected regular approval database");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let parent = private_dir.symlink_metadata()?;
                    ensure!(
                        parent.is_dir()
                            && (parent.permissions().mode() | meta.permissions().mode()) & 0o077
                                == 0,
                        "approval storage must be private"
                    );
                }
                Ok(Some(Self(path)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn connect(&self, access: OpenFlags) -> Result<Connection> {
        let db = Connection::open_with_flags(&self.0, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        Ok(db)
    }

    /// Only mode activation initializes the server-owned database. Independent
    /// gateway and Web processes serialize changes via SQLite's writer lock.
    pub fn open(private_dir: &Path) -> Result<Self> {
        let path = private_dir.join(FILE);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let meta = private_dir.symlink_metadata()?;
            ensure!(
                meta.is_dir() && meta.permissions().mode() & 0o077 == 0,
                "approval directory must be private"
            );
            options.mode(0o600);
        }
        if let Err(e) = options.open(&path)
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
        let store = Self::existing(private_dir)?
            .ok_or_else(|| eyre::eyre!("approval storage disappeared"))?;
        store
            .connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?
            .execute_batch(
                "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS policies(workspace TEXT PRIMARY KEY, body BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS changes(workspace TEXT NOT NULL, key TEXT NOT NULL,
                   body BLOB NOT NULL, PRIMARY KEY(workspace,key));
             COMMIT;",
            )?;
        Ok(store)
    }

    pub fn list(&self, workspace: &str) -> Result<Policy> {
        read_policy(&self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?, workspace)
    }

    /// A replaced directory or account must not silently revert a managed workspace to ordinary mode.
    /// Server workspace keys contain (owner, canonical root, directory identity).
    pub fn managed_at(&self, root: &Path) -> Result<Option<(String, Policy)>> {
        managed_at(&self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?, root)
    }

    pub fn set_managed(
        &self,
        workspace: &str,
        expected: u64,
        enabled: bool,
    ) -> Result<Result<u64, Conflict>> {
        self.change_mode(workspace, expected, enabled, None)
    }

    pub fn set_workspace_mode(
        &self,
        workspace: &str,
        root: &Path,
        expected: u64,
        enabled: bool,
    ) -> Result<Result<u64, Conflict>> {
        self.change_mode(workspace, expected, enabled, Some(root))
    }

    fn change_mode(
        &self,
        workspace: &str,
        expected: u64,
        enabled: bool,
        root: Option<&Path>,
    ) -> Result<Result<u64, Conflict>> {
        let mut db = self.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(root) = root
            && let Some((active, _)) = managed_at(&tx, root)?
            && active != workspace
        {
            return Ok(Err(Conflict::Unmanaged));
        }
        let mut policy = read_policy(&tx, workspace)?;
        if policy.revision != expected {
            return Ok(Err(Conflict::Revision));
        }
        if policy.managed != enabled {
            policy.managed = enabled;
            policy.revision = next_revision(expected)?;
            write_policy(&tx, workspace, &policy)?;
        }
        tx.commit()?;
        Ok(Ok(policy.revision))
    }

    pub fn applied(
        &self,
        workspace: &str,
        key: &str,
        revision: u64,
        preview: Uuid,
    ) -> Result<Option<Result<Applied, Conflict>>> {
        prior(
            &self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?,
            workspace,
            key,
            revision,
            preview,
        )
    }

    pub fn apply(
        &self,
        workspace: &str,
        key: &str,
        revision: u64,
        preview: Uuid,
        change: Change,
    ) -> Result<Result<Applied, Conflict>> {
        self.commit(workspace, key, revision, preview, change, None)
    }

    pub fn approve(
        &self,
        workspace: &str,
        key: &str,
        revision: u64,
        preview: Uuid,
        request: (String, Uuid),
        rule: ResourceRule,
    ) -> Result<Result<Applied, Conflict>> {
        let change = Change::Create(rule, Source::Approval(request.1));
        self.commit(workspace, key, revision, preview, change, Some(request))
    }

    fn commit(
        &self,
        workspace: &str,
        key: &str,
        revision: u64,
        preview: Uuid,
        change: Change,
        approved_request: Option<(String, Uuid)>,
    ) -> Result<Result<Applied, Conflict>> {
        let mut db = self.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(result) = prior(&tx, workspace, key, revision, preview)? {
            return Ok(result);
        }
        let mut policy = read_policy(&tx, workspace)?;
        if !policy.managed {
            return Ok(Err(Conflict::Unmanaged));
        }
        if policy.revision != revision {
            return Ok(Err(Conflict::Revision));
        }
        policy.revision = next_revision(revision)?;
        let (rule_id, action) = match change {
            Change::Create(rule, source) => {
                let id = Uuid::new_v4();
                policy.rules.insert(
                    id,
                    Entry {
                        rule,
                        revision: policy.revision,
                        source,
                    },
                );
                (id, Action::Create)
            }
            Change::Update(id, rule) => {
                let Some(entry) = policy.rules.get_mut(&id) else {
                    return Ok(Err(Conflict::RuleMissing));
                };
                *entry = Entry {
                    rule,
                    revision: policy.revision,
                    source: Source::Settings,
                };
                (id, Action::Update)
            }
            Change::Delete(id) => {
                if policy.rules.remove(&id).is_none() {
                    return Ok(Err(Conflict::RuleMissing));
                }
                (id, Action::Delete)
            }
        };
        let saved = Saved {
            preview,
            expected_revision: revision,
            applied_at: chrono::Utc::now(),
            applied: Applied {
                approved_request,
                rule_id,
                revision: policy.revision,
                action,
            },
        };
        write_policy(&tx, workspace, &policy)?;
        tx.execute(
            "INSERT INTO changes(workspace,key,body) VALUES (?1,?2,?3)",
            params![workspace, key, serde_json::to_vec(&saved)?],
        )?;
        tx.commit()?;
        Ok(Ok(saved.applied))
    }
}

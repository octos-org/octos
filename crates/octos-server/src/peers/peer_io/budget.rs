use super::{
    PEER_FILE_READ_CAP_LARGE, PeerFileRead, imp, read_peer_control_file, read_peer_identity_file,
};
use crate::peers::staged_peer_dir;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

const USAGE: &str = "token_budget_usage";
const PENDING: &str = "token_budget_error";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PeerTokenBudgetStatus {
    pub(crate) limit: u64,
    pub(crate) used: u64,
}

/// The limit can still be reported when the usage records cannot be trusted.
#[derive(Debug)]
pub(in crate::peers) struct BudgetStatusError {
    limit: Option<u64>,
    pub(in crate::peers) message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PeerListBudget {
    pub state: &'static str,
    pub limit: Option<u64>,
    pub used: Option<u64>,
}

impl PeerListBudget {
    pub fn read(root: &Path, slug: &str) -> Option<Self> {
        match peer_token_budget_status(root, slug) {
            Ok(status) => status.map(|budget| Self {
                state: if budget.used >= budget.limit {
                    "capped"
                } else {
                    "healthy"
                },
                limit: Some(budget.limit),
                used: Some(budget.used),
            }),
            Err(error) => Some(Self {
                state: "blocked",
                limit: error.limit,
                used: None,
            }),
        }
    }
}

impl std::fmt::Display for PeerListBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tokens = |value: Option<u64>| value.map_or_else(|| "?".to_owned(), |n| n.to_string());
        write!(
            f,
            "{} {}/{}",
            self.state,
            tokens(self.used),
            tokens(self.limit)
        )
    }
}

// A charge, recovery, and final purge must not interleave on this directory.
fn with_budget<T>(
    root: &Path,
    slug: &str,
    operation: impl FnOnce(&Path, u64) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let Some(dir) = staged_peer_dir(root, slug) else {
        return Ok(None);
    };
    let dir = super::mutation_key(&dir);
    let lock = super::lock_for_key(dir.clone());
    let _mutation = lock.lock().unwrap_or_else(|p| p.into_inner());
    let limit = match read_peer_identity_file(&dir, "token_budget") {
        PeerFileRead::Missing => return Ok(None),
        PeerFileRead::Invalid(error) => {
            return Err(format!("cannot read peer '{slug}' token budget: {error}"));
        }
        PeerFileRead::Valid(text) => text
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("peer '{slug}' has an invalid token budget"))?,
    };
    operation(&dir, limit)
        .map(Some)
        .map_err(|err| format!("peer '{slug}' token budget: {err}"))
}

fn read(dir: &Path, leaf: &str) -> Result<Option<String>, String> {
    read_peer_control_file(dir, leaf, PEER_FILE_READ_CAP_LARGE)
        .map_err(|e| format!("cannot read {leaf}: {e}"))
}

// If the usage file and the error record are both unwritable (e.g. ENOSPC),
// keep the actual charges until the running server can persist them. Access to
// one peer is already serialized by with_budget; no global lock spans file I/O.
static UNWRITTEN: LazyLock<Mutex<HashMap<PathBuf, Vec<String>>>> = LazyLock::new(Default::default);

fn persist_unwritten(dir: &Path, new_charge: Option<String>, write: bool) -> Result<(), String> {
    let mut peers = UNWRITTEN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(charge) = new_charge {
        peers.entry(dir.to_owned()).or_default().push(charge);
    }
    let Some(unwritten) = peers.get(dir) else {
        return Ok(());
    };
    if !write {
        return Err("unsettled usage awaits the next admission".into());
    }
    let mut record = unwritten.join("\n");
    drop(peers);
    // Preserve opaque legacy errors alongside new charges for manual reconciliation.
    if let Some(older) = read(dir, PENDING)? {
        record.push('\n');
        record.push_str(&older);
    }
    imp::write_peer_file_atomic(dir, PENDING, &record, true).map_err(|e| e.to_string())?;
    forget_unwritten(dir);
    Ok(())
}

pub(in crate::peers) fn forget_unwritten(dir: &Path) {
    UNWRITTEN
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(dir);
}

fn charge_fields(line: &str) -> Result<(&str, u64), String> {
    let mut fields = line.split_whitespace();
    let (Some(id), Some(amount), None) = (fields.next(), fields.next(), fields.next()) else {
        return Err("invalid token usage record".into());
    };
    let tokens = amount
        .parse::<u64>()
        .map_err(|_| "invalid token usage amount")?;
    Ok((id, tokens))
}

fn usage(text: &str) -> Result<HashMap<&str, u64>, String> {
    let mut turns = HashMap::new();
    for line in text.lines() {
        let (id, tokens) = charge_fields(line)?;
        if turns.insert(id, tokens).is_some_and(|old| old != tokens) {
            return Err(format!("conflicting token usage for turn {id}"));
        }
    }
    Ok(turns)
}

pub(in crate::peers) fn peer_token_budget_status(
    root: &Path,
    slug: &str,
) -> Result<Option<PeerTokenBudgetStatus>, BudgetStatusError> {
    status(root, slug, false)
}

pub(crate) fn admit_peer_token_budget(
    root: &Path,
    slug: &str,
) -> Result<Option<PeerTokenBudgetStatus>, String> {
    status(root, slug, true).map_err(|error| error.message)
}

const MANUAL: &str = "unverifiable token_budget_error; an administrator must reconcile usage before manually clearing it";

fn status(
    root: &Path,
    slug: &str,
    recover: bool,
) -> Result<Option<PeerTokenBudgetStatus>, BudgetStatusError> {
    let mut configured_limit = None;
    with_budget(root, slug, |dir, limit| {
        configured_limit = Some(limit);
        persist_unwritten(dir, None, recover)?;
        let pending = read(dir, PENDING)?;
        let recorded = read(dir, USAGE)?;
        let mut turns = usage(recorded.as_deref().unwrap_or_default())?;
        if let Some(ref pending) = pending {
            let mut missing = String::new();
            for line in pending.split('\n') {
                let (owner, charge) = line.split_once('\t').ok_or(MANUAL)?;
                if owner != slug {
                    return Err(MANUAL.into());
                }
                let (id, tokens) = charge_fields(charge).map_err(|_| MANUAL)?;
                match turns.insert(id, tokens) {
                    Some(old) if old != tokens => {
                        return Err(format!("conflicting amounts for turn {id}; {MANUAL}"));
                    }
                    None => missing.push_str(&format!("{id} {tokens}\n")),
                    Some(_) => {}
                }
            }
            if !recover {
                return Err("unsettled usage awaits the next admission".into());
            }
            let recorded = recorded
                .as_ref()
                .ok_or("missing usage while charges are pending")?;
            if !recorded.is_empty() && !recorded.ends_with('\n')
                || recorded.len() + missing.len() > PEER_FILE_READ_CAP_LARGE
            {
                return Err("incomplete or oversized token usage".into());
            }
            // A failed flush can leave a whole row visible. Flush even if every
            // turn is already present, before discarding our only retry record.
            imp::append_recovered_usage(dir, &missing)
                .map_err(|e| format!("cannot settle usage: {e}"))?;
            imp::clear_budget_error(dir).map_err(|e| format!("cannot clear {PENDING}: {e}"))?;
        }
        let used = turns.values().copied().fold(0_u64, u64::saturating_add);
        Ok(PeerTokenBudgetStatus { limit, used })
    })
    .map_err(|message| BudgetStatusError {
        limit: configured_limit,
        message,
    })
}

pub(crate) fn charge_peer_token_budget(
    root: &Path,
    slug: &str,
    turn_id: &str,
    tokens: u64,
) -> Result<(), String> {
    with_budget(root, slug, |dir, _| {
        let result = read(dir, PENDING).and_then(|pending| {
            if pending.is_some() {
                return Err("outstanding usage".to_owned());
            }
            let text = read(dir, USAGE)?;
            match usage(text.as_deref().unwrap_or_default())?.get(turn_id) {
                Some(&paid) if paid == tokens => Ok(()),
                Some(paid) => Err(format!(
                    "conflicting amounts for turn {turn_id}: {paid} recorded, {tokens} reported"
                )),
                None => imp::append_peer_line(dir, USAGE, &format!("{turn_id} {tokens}\n"), true)
                    .map_err(|err| err.to_string()),
            }
        });
        if let Err(cause) = result {
            let debt = format!("{slug}\t{turn_id} {tokens}");
            persist_unwritten(dir, Some(debt), true).map_err(|err| {
                format!("cannot record turn {turn_id} ({tokens} tokens): {cause}; cannot save pending charge: {err} (held in memory)")
            })?;
            return Err(format!("cannot record turn {turn_id}: {cause}; charge pending"));
        }
        Ok(())
    })
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn next_admission_settles_failed_terminal_charges_once() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("worker");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("brief.md"), "worker").unwrap();
        fs::write(dir.join("token_budget"), "12").unwrap();
        let charge = |turn, tokens| charge_peer_token_budget(root.path(), "worker", turn, tokens);
        let admit = || admit_peer_token_budget(root.path(), "worker");
        charge("earlier", 3).unwrap();
        let file = dir.join(USAGE);
        let saved = dir.join("saved");
        let original = fs::metadata(&file).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&file, readonly).unwrap();
        // Privileged Unix test runners can write through read-only permissions.
        if fs::OpenOptions::new().append(true).open(&file).is_ok() {
            fs::rename(&file, &saved).unwrap();
            fs::create_dir(&file).unwrap();
        }
        assert!(charge("first", 4).is_err());
        assert!(admit().is_err());
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(charge("second", 5).is_err()));
            assert!(charge("first", 4).is_err());
        });
        if saved.exists() {
            fs::remove_dir(&file).unwrap();
            fs::rename(saved, &file).unwrap();
        }
        fs::set_permissions(&file, original).unwrap();
        let row = PeerListBudget::read(root.path(), "worker").unwrap();
        assert_eq!((row.state, row.used), ("blocked", None));
        assert_eq!(fs::read_to_string(&file).unwrap(), "earlier 3\n");
        let status = admit().unwrap().unwrap();
        assert_eq!((status.used, status.limit), (12, 12));
        assert!(!dir.join(PENDING).exists());
        charge("first", 4).unwrap();
        assert_eq!(admit().unwrap(), Some(status));
        assert_eq!(fs::read_to_string(file).unwrap().lines().count(), 3);
        assert!(charge("first", 5).is_err());
        assert!(admit().is_err());
    }
}

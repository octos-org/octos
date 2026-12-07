//! Single planning occurrence for clients driving a durable workflow.
//!
//! Open this guard on a blocking thread in a private, host-owned run directory.
//! Keep it through validation and publication of the initial plan, then drop
//! it before dispatching pages. A resumed pending occurrence must be reconciled
//! with the provider-facing turn before that turn may be started again.

use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub struct PlanAdmission {
    directory: PathBuf,
    _lock: File,
    plan: Option<Value>,
    /// The intent existed before this opener acquired the lock. If there is
    /// no committed plan, look up the original occurrence at the turn owner.
    pub resumed: bool,
}

impl PlanAdmission {
    pub fn open(directory: &Path, occurrence: &str, request: &Value) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("admission.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let intent = json!({"occurrence": occurrence, "request": request});
        let previous = read_optional(&directory.join("intent.json"))?;
        let plan = read_optional(&directory.join("plan.json"))?;
        match &previous {
            Some(value) if *value != intent => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workflow request changed under an existing occurrence",
                ));
            }
            None if plan.is_some() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "plan has no admission intent",
                ));
            }
            None => publish(directory, "intent.json", &intent)?,
            Some(_) => (),
        }
        Ok(Self {
            directory: directory.to_owned(),
            _lock: lock,
            resumed: previous.is_some(),
            plan,
        })
    }

    pub fn plan(&self) -> Option<&Value> {
        self.plan.as_ref()
    }

    /// The caller validates the plan against its own activity contract first.
    pub fn publish_plan(&mut self, plan: &Value) -> io::Result<()> {
        if let Some(existing) = &self.plan {
            if existing != plan {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "workflow plan already frozen",
                ));
            }
            return Ok(());
        }
        publish(&self.directory, "plan.json", plan)?;
        self.plan = Some(plan.clone());
        Ok(())
    }
}

fn read_optional(path: &Path) -> io::Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn publish(directory: &Path, name: &str, value: &Value) -> io::Result<()> {
    let mut tmp = NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut tmp, value)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(directory.join(name))?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_plan_survives_reopen_and_concurrent_starters() {
        let dir = tempfile::tempdir().unwrap();
        let requested = json!({"items":["a","b"]});
        // Simulate a host dying after persisting intent and before publication.
        assert!(
            !PlanAdmission::open(dir.path(), "turn", &requested)
                .unwrap()
                .resumed
        );
        let generated = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut admission =
                        PlanAdmission::open(dir.path(), "turn", &requested).unwrap();
                    assert!(admission.resumed);
                    if admission.plan().is_none() {
                        generated.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        admission.publish_plan(&json!(["work", "review"])).unwrap();
                    }
                    assert_eq!(admission.plan(), Some(&json!(["work", "review"])));
                });
            }
        });
        assert_eq!(generated.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(PlanAdmission::open(dir.path(), "turn", &json!({"items":[]})).is_err());
    }
}

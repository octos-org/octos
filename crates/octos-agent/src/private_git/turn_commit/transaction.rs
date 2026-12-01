use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::files::Entry;
use super::repository::{Binding, Entries, Repository, STALE};
use super::{Images, Result, UNAVAILABLE};

fn nonce() -> String {
    octos_core::ui_protocol::TurnId::new().0.to_string()
}

#[derive(Deserialize, Serialize)]
struct Review {
    id: String,
    binding: Binding,
    tree: String,
    entries: Entries,
    transaction: Option<Publication>,
}

#[derive(Deserialize, Serialize)]
struct Publication {
    token: String,
    message: String,
    new_branch: Option<String>,
    commit: String,
    identity: (String, String),
    published: bool,
}
impl Review {
    fn valid(&self) -> bool {
        use super::super::is_object_id;
        use super::repository::{safe_file_path, safe_ref_path};
        // A corrupt journal must never turn a stage directory into an absolute
        // path or a stored blob entry into additional update-index records.
        is_object_id(&self.tree)
            && is_object_id(&self.binding.head)
            && safe_ref_path(&self.binding.branch)
            && (1..=100).contains(&self.entries.len())
            && self.entries.iter().all(|(p, (a, b))| {
                safe_file_path(p)
                    && [a, b].into_iter().flatten().all(|e| {
                        e.split_once(' ').is_some_and(|(m, id)| {
                            matches!(m, "100644" | "100755") && is_object_id(id)
                        })
                    })
            })
            && self.transaction.as_ref().is_none_or(|op| {
                op.token.len() == 36
                    && op.token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                    && is_object_id(&op.commit)
                    && op.new_branch.as_deref().is_none_or(safe_ref_path)
            })
    }
    fn receipt(&self) -> Value {
        let p = self
            .transaction
            .as_ref()
            .expect("receipt requires a publication");
        json!({"review_id":self.id,"branch":p.new_branch.as_deref().unwrap_or(&self.binding.branch),"commit":p.commit})
    }
}

struct State<'a> {
    dir: &'a Path,
    _lock: File,
}

impl<'a> State<'a> {
    fn open(workspace: &Path, dir: &'a Path) -> Result<Self> {
        // The CLI derives dir from the authenticated scope in private server
        // storage. Refuse accidental placement inside the model's workspace.
        if !dir.is_absolute() || dir.starts_with(workspace) {
            return Err(UNAVAILABLE);
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|_| UNAVAILABLE)?;
        if fs::canonicalize(dir)
            .map_err(|_| UNAVAILABLE)?
            .starts_with(fs::canonicalize(workspace).map_err(|_| "turn_commit_no_repo")?)
        {
            return Err(UNAVAILABLE);
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .mode(0o600)
            .read(true)
            .write(true)
            .open(dir.join("publication.lock"))
            .map_err(|_| UNAVAILABLE)?;
        FileExt::lock_exclusive(&lock).map_err(|_| UNAVAILABLE)?;
        // SIGKILL skips TempDir::drop. All operations in this scope hold the
        // same lock, so a private Git scratch directory here is now abandoned.
        for entry in fs::read_dir(dir).map_err(|_| UNAVAILABLE)? {
            let entry = entry.map_err(|_| UNAVAILABLE)?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"octos-git-")
                && entry.file_type().map_err(|_| UNAVAILABLE)?.is_dir()
            {
                fs::remove_dir_all(entry.path()).map_err(|_| UNAVAILABLE)?;
            }
        }
        Ok(Self { dir, _lock: lock })
    }
    fn load(&self) -> Result<Option<Review>> {
        for filename in ["receipt.json", "publication.json"] {
            match File::open(self.dir.join(filename)) {
                Ok(f) => {
                    if f.metadata().map_err(|_| UNAVAILABLE)?.len() > 1024 * 1024 {
                        return Err(UNAVAILABLE);
                    }
                    let review: Review = serde_json::from_reader(f).map_err(|_| UNAVAILABLE)?;
                    return review.valid().then_some(Some(review)).ok_or(UNAVAILABLE);
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        // An interrupted publication with damaged metadata must never fall
        // back to offering a second commit for an unchanged source branch.
        for entry in fs::read_dir(self.dir).map_err(|_| UNAVAILABLE)? {
            let entry = entry.map_err(|_| UNAVAILABLE)?;
            if entry.file_type().map_err(|_| UNAVAILABLE)?.is_dir()
                && entry
                    .path()
                    .join("started")
                    .try_exists()
                    .map_err(|_| UNAVAILABLE)?
            {
                return Err(UNAVAILABLE);
            }
        }
        Ok(None)
    }
    fn save(&self, r: &Review) -> Result<()> {
        if r.transaction.as_ref().is_some_and(|op| op.published) {
            self.write("receipt.json", r)?;
        }
        self.write("publication.json", r)
    }
    fn write(&self, filename: &str, r: &Review) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.dir).map_err(|_| UNAVAILABLE)?;
        serde_json::to_writer(&mut tmp, r).map_err(|_| UNAVAILABLE)?;
        tmp.flush()
            .and_then(|()| tmp.as_file().sync_all())
            .map_err(|_| UNAVAILABLE)?;
        tmp.persist(self.dir.join(filename))
            .map_err(|_| UNAVAILABLE)?;
        sync_dir(self.dir)
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(|_| UNAVAILABLE)
}

fn object_paths(objects: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for dir in fs::read_dir(objects).map_err(|_| UNAVAILABLE)? {
        let dir = dir.map_err(|_| UNAVAILABLE)?;
        let prefix = dir.file_name().into_string().map_err(|_| UNAVAILABLE)?;
        if prefix == "info" || prefix == "pack" {
            continue;
        }
        if prefix.len() != 2
            || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
            || !dir.file_type().map_err(|_| UNAVAILABLE)?.is_dir()
        {
            return Err(UNAVAILABLE);
        }
        for file in fs::read_dir(dir.path()).map_err(|_| UNAVAILABLE)? {
            let file = file.map_err(|_| UNAVAILABLE)?;
            let name = file.file_name().into_string().map_err(|_| UNAVAILABLE)?;
            if ![38, 62].contains(&name.len())
                || !name.bytes().all(|b| b.is_ascii_hexdigit())
                || !file.file_type().map_err(|_| UNAVAILABLE)?.is_file()
            {
                return Err(UNAVAILABLE);
            }
            paths.push(PathBuf::from(&prefix).join(name));
        }
    }
    Ok(paths)
}

fn save_candidate(repo: &Repository, stage: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(stage)
        .map_err(|_| UNAVAILABLE)?;
    let objects = stage.join("objects");
    fs::create_dir(&objects).map_err(|_| UNAVAILABLE)?;
    for path in object_paths(&repo.objects)? {
        let target = objects.join(&path);
        let parent = target.parent().ok_or(UNAVAILABLE)?;
        fs::create_dir_all(parent).map_err(|_| UNAVAILABLE)?;
        fs::copy(repo.objects.join(path), &target).map_err(|_| UNAVAILABLE)?;
        File::open(&target)
            .and_then(|f| f.sync_all())
            .map_err(|_| UNAVAILABLE)?;
        sync_dir(parent)?;
    }
    sync_dir(&objects)?;
    sync_dir(stage)
}

fn publish_objects(repo: &Repository, stage: &Path) -> Result<()> {
    let staged = stage.join("objects");
    for path in object_paths(&staged)? {
        let bytes = fs::read(staged.join(&path)).map_err(|_| UNAVAILABLE)?;
        let entry = Entry::at(&repo.git, &Path::new("objects").join(path), true)
            .map_err(|_| UNAVAILABLE)?;
        match entry.install(&bytes, 0o444, false) {
            Ok(()) => {}
            Err(e)
                if e.kind() == ErrorKind::AlreadyExists
                    && entry.read(bytes.len()).is_ok_and(|(b, _)| b == bytes) => {}
            Err(_) => return Err(UNAVAILABLE),
        }
    }
    Ok(())
}

// Standard Git lock names exclude cooperating Git writers, including checkout,
// pack-refs and ordinary index updates. Complete random ownership markers are
// linked into place atomically. A restarted process can reclaim exactly its
// durable operation's markers without deleting a different writer's lock.
struct Locks {
    token: String,
    entries: Vec<Entry>,
    recovered_all: bool,
}
impl Locks {
    fn paths(review: &Review) -> Vec<String> {
        let tx = review.transaction.as_ref().expect("publication");
        let mut names = vec![
            "HEAD.lock".into(),
            "index.lock".into(),
            "packed-refs.lock".into(),
            format!("refs/heads/{}.lock", review.binding.branch),
        ];
        if let Some(new) = &tx.new_branch {
            names.push(format!("refs/heads/{new}.lock"))
        }
        names.sort();
        names.dedup();
        names
    }
    fn acquire(git: &File, review: &Review) -> Result<Self> {
        let tx = review.transaction.as_ref().expect("publication");
        let mut locks = Self {
            token: tx.token.clone(),
            entries: vec![],
            recovered_all: true,
        };
        for name in Self::paths(review) {
            let e = Entry::at(git, Path::new(&name), true).map_err(|_| UNAVAILABLE)?;
            match e.install(locks.token.as_bytes(), 0o600, false) {
                Ok(()) => locks.recovered_all = false,
                Err(err)
                    if err.kind() == ErrorKind::AlreadyExists
                        && e.read(256).is_ok_and(|(b, _)| b == locks.token.as_bytes()) => {}
                Err(_) => return Err(UNAVAILABLE),
            }
            locks.entries.push(e);
        }
        Ok(locks)
    }
    fn clean_published(git: &File, review: &Review) {
        let tx = review.transaction.as_ref().expect("publication");
        for name in Self::paths(review) {
            if let Ok(e) = Entry::at(git, Path::new(&name), false) {
                e.release(tx.token.as_bytes())
            }
        }
    }
}
impl Drop for Locks {
    fn drop(&mut self) {
        for e in &self.entries {
            e.release(self.token.as_bytes());
        }
    }
}

// Written and synced while the standard Git locks are held. A published
// marker survives subsequent user ref movement, so recovery doesn't try to
// re-publish a transaction that the user has since reverted or advanced.
fn mark(stage: &Path, name: &str) -> Result<()> {
    match File::create_new(stage.join(name)) {
        Ok(f) => f.sync_all().map_err(|_| UNAVAILABLE)?,
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return Err(UNAVAILABLE),
    }
    sync_dir(stage)
}

fn finish(
    state: &State<'_>,
    workspace: &Path,
    images: &Images,
    review: &mut Review,
) -> Result<Value> {
    let git = review.binding.git_directory(workspace)?;
    let op = review.transaction.as_ref().ok_or(UNAVAILABLE)?;
    let stage = state.dir.join(&op.token);
    if op.published {
        Locks::clean_published(&git, review);
        let _ = fs::remove_dir_all(stage);
        return Ok(review.receipt());
    }
    let locks = Locks::acquire(&git, review)?;
    let repo = Repository::open(workspace, state.dir)?;
    if !review.binding.same_repository(&repo.binding) {
        return Err(STALE);
    }
    let branch = op.new_branch.as_deref().unwrap_or(&review.binding.branch);
    let tip = repo.tip(branch)?;
    let current = op.new_branch.is_none();
    let started = stage.join("started").is_file();
    let already_published =
        stage.join("ref-published").is_file() || (started && tip.as_deref() == Some(&op.commit));
    if !already_published {
        // A person may have removed the crashed process's locks and reset
        // the ref back to its old value. Recreating a missing lock cannot
        // prove that the original compare-and-swap still belongs to us.
        if started && !locks.recovered_all {
            return Err(STALE);
        }
        let expected = if current {
            Some(review.binding.head.as_str())
        } else {
            None
        };
        let reject = if repo.binding != review.binding {
            Some(STALE)
        } else if tip.as_deref() != expected {
            Some(if current {
                STALE
            } else {
                "turn_commit_branch_exists"
            })
        } else {
            None
        };
        let verification = if let Some(kind) = reject {
            Err(kind)
        } else {
            repo.candidate(images)
                .and_then(|c| {
                    (c.tree == review.tree
                        && c.identity == op.identity
                        && c.entries == review.entries)
                        .then_some(())
                        .ok_or(STALE)
                })
                .and_then(|()| {
                    if current {
                        Ok(())
                    } else {
                        repo.validate_new_branch(branch)
                    }
                })
        };
        if let Err(e) = verification {
            // Nothing was published. A stale confirmation cannot spring back
            // to life on restart, and an existing destination stays editable.
            if started {
                return Err(e);
            }
            review.transaction = None;
            state.save(review)?;
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
        publish_objects(&repo, &stage)?;
        let reference = Entry::at(&repo.git, Path::new(&format!("refs/heads/{branch}")), true)
            .map_err(|_| UNAVAILABLE)?;
        mark(&stage, "started")?;
        reference
            .install(format!("{}\n", op.commit).as_bytes(), 0o644, current)
            .map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    "turn_commit_branch_exists"
                } else {
                    UNAVAILABLE
                }
            })?;
    }
    mark(&stage, "ref-published")?;
    let same_checkout = repo.binding.branch == review.binding.branch;
    let branch_advanced = already_published && tip.as_deref() != Some(&op.commit);
    if current
        && same_checkout
        && !branch_advanced
        && let Some(bytes) = repo.advance_index(&review.entries, true)?
    {
        Entry::at(&repo.git, Path::new("index"), false)
            .map_err(|_| UNAVAILABLE)?
            .install(&bytes, repo.index_mode(), true)
            .map_err(|_| UNAVAILABLE)?;
    }
    review.transaction.as_mut().ok_or(UNAVAILABLE)?.published = true;
    state.save(review)?;
    let _ = fs::remove_dir_all(stage);
    Ok(review.receipt())
}

pub(super) fn prepare(workspace: &Path, dir: &Path, images: &Images) -> Result<Value> {
    let state = State::open(workspace, dir)?;
    let old = state.load()?;
    if let Some(mut r) = old
        && r.transaction.is_some()
    {
        return finish(&state, workspace, images, &mut r);
    }
    let repo = Repository::open(workspace, state.dir)?;
    let candidate = repo.candidate(images)?;
    let review = Review {
        id: nonce(),
        binding: repo.binding.clone(),
        tree: candidate.tree,
        entries: candidate.entries,
        transaction: None,
    };
    state.save(&review)?;
    let count = candidate.files.len();
    let subject = if count == 1 {
        "Update one file".to_string()
    } else {
        format!("Update {count} files")
    };
    Ok(
        json!({"review_id":review.id,"branch":review.binding.branch,"head":review.binding.head,"files":candidate.files,"suggested_message":subject}),
    )
}

pub(super) fn apply(
    workspace: &Path,
    dir: &Path,
    images: &Images,
    id: &str,
    message: &str,
    new_branch: Option<&str>,
) -> Result<Value> {
    let state = State::open(workspace, dir)?;
    let mut review = state.load()?.ok_or(STALE)?;
    if id != review.id {
        return Err(STALE);
    }
    if let Some(tx) = &review.transaction {
        if tx.new_branch.as_deref() != new_branch || tx.message != message {
            return Err(STALE);
        }
        return finish(&state, workspace, images, &mut review);
    }
    if message.trim().is_empty() || message.len() > 4096 || message.contains('\0') {
        return Err("turn_commit_invalid_message");
    }
    let repo = Repository::open(workspace, state.dir)?;
    if repo.binding != review.binding {
        return Err(STALE);
    }
    if let Some(name) = new_branch {
        repo.validate_new_branch(name)?;
    }
    let candidate = repo.candidate(images)?;
    if candidate.tree != review.tree {
        return Err(STALE);
    }
    let commit = repo.make_commit(&candidate, message)?;
    let token = nonce();
    save_candidate(&repo, &dir.join(&token))?;
    review.transaction = Some(Publication {
        token,
        message: message.to_owned(),
        new_branch: new_branch.map(str::to_owned),
        commit,
        identity: candidate.identity,
        published: false,
    });
    state.save(&review)?;
    finish(&state, workspace, images, &mut review)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_current_branch_after_ref_before_index() {
        use crate::progress::FileImage;
        use std::process::Command;

        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let (root, state) = (root.path(), state.path());
        crate::private_git::init_project_repo(root).unwrap();
        let git = |args: &str| {
            let mut cmd = Command::new("git");
            let result = cmd
                .current_dir(root)
                .args(args.split_whitespace())
                .output()
                .unwrap();
            assert!(result.status.success());
            String::from_utf8(result.stdout).unwrap()
        };
        git("-c commit.gpgSign=false commit --allow-empty -qm base");
        fs::write(root.join("owned"), "turn").unwrap();
        let after = FileImage::File {
            content: "turn".into(),
            executable: false,
        };
        let images = Images::from([("owned".into(), (FileImage::Absent, after))]);
        let review = prepare(root, state, &images).unwrap();
        let id = review["review_id"].as_str().unwrap();
        let confirm = || apply(root, state, &images, id, "message", None);
        let lock = root.join(".git/index.lock");
        fs::write(&lock, "independent Git writer").unwrap();
        assert_eq!(confirm(), Err(UNAVAILABLE));
        fs::remove_file(lock).unwrap();
        let journal = State::open(root, state).unwrap().load().unwrap().unwrap();
        let op = journal.transaction.unwrap();
        let stage = state.join(&op.token);
        publish_objects(&Repository::open(root, state).unwrap(), &stage).unwrap();
        mark(&stage, "started").unwrap();
        git(&format!("update-ref refs/heads/main {}", op.commit));
        let receipt = prepare(root, state, &images).unwrap();
        assert_eq!(receipt["commit"], op.commit);
        assert!(git("diff --cached --name-only").is_empty());
        assert_eq!(confirm().unwrap(), receipt);
    }
}

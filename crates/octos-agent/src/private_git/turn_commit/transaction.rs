use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::GitConfig;
use super::files::Entry;
use super::repository::{Binding, Repository, STALE};
use super::{Images, Result, UNAVAILABLE};

#[derive(Deserialize, Serialize)]
struct Review {
    id: String,
    binding: Binding,
    tree: String,
    confirmed: Option<ConfirmedCommit>,
}

#[derive(Deserialize, Serialize)]
struct ConfirmedCommit {
    message: String,
    new_branch: Option<String>,
    commit: String,
    applied: bool,
}

struct State<'a> {
    dir: &'a Path,
    directory: File,
}

impl<'a> State<'a> {
    fn open(workspace: &Path, dir: &'a Path) -> Result<Self> {
        if !dir.is_absolute()
            || fs::canonicalize(dir)
                .map_err(|_| UNAVAILABLE)?
                .starts_with(fs::canonicalize(workspace).map_err(|_| "turn_commit_no_repo")?)
        {
            return Err(UNAVAILABLE);
        }
        // Serialize independent clients of the same turn, including different
        // Core processes. The OS releases the directory lock on exit.
        let lock = File::open(dir).map_err(|_| UNAVAILABLE)?;
        FileExt::lock_exclusive(&lock).map_err(|_| UNAVAILABLE)?;
        for entry in fs::read_dir(dir).map_err(|_| UNAVAILABLE)? {
            let entry = entry.map_err(|_| UNAVAILABLE)?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"octos-git-")
            {
                fs::remove_dir_all(entry.path()).map_err(|_| UNAVAILABLE)?;
            }
        }
        Ok(Self {
            dir,
            directory: lock,
        })
    }

    fn load(&self) -> Result<Option<Review>> {
        match File::open(self.dir.join("review.json")) {
            Ok(file) => serde_json::from_reader(file)
                .map(Some)
                .map_err(|_| UNAVAILABLE),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(UNAVAILABLE),
        }
    }

    fn save(&self, review: &Review) -> Result<()> {
        let tmp = tempfile::NamedTempFile::new_in(self.dir).map_err(|_| UNAVAILABLE)?;
        serde_json::to_writer(tmp.as_file(), review).map_err(|_| UNAVAILABLE)?;
        tmp.as_file().sync_all().map_err(|_| UNAVAILABLE)?;
        tmp.persist(self.dir.join("review.json"))
            .map_err(|_| UNAVAILABLE)?;
        self.directory.sync_all().map_err(|_| UNAVAILABLE)
    }
}

// Only loose objects written by Git in this call live in this private
// directory. Install them without following paths in the destination repo.
fn publish_objects(repo: &Repository) -> Result<()> {
    let copy = || -> std::io::Result<()> {
        for bucket in fs::read_dir(&repo.objects)? {
            let bucket = bucket?;
            let name = bucket.file_name();
            if name == "info" || name == "pack" {
                continue;
            }
            for object in fs::read_dir(bucket.path())? {
                let object = object?;
                let target = Path::new("objects").join(&name).join(object.file_name());
                let entry = Entry::at(&repo.git, &target, true)?;
                match entry.install_object(&fs::read(object.path())?) {
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    written => written?,
                }
            }
        }
        Ok(())
    };
    copy().map_err(|_| UNAVAILABLE)
}

fn result(review: &Review, confirmed: &ConfirmedCommit) -> Value {
    json!({
        "review_id": review.id,
        "branch": confirmed.new_branch.as_deref().unwrap_or(&review.binding.branch),
        "commit": confirmed.commit,
    })
}

fn publish(
    state: &State<'_>,
    repo: &Repository,
    review: &mut Review,
    config: Option<&GitConfig>,
) -> Result<Value> {
    let confirmed = review.confirmed.as_ref().ok_or(UNAVAILABLE)?;
    let branch = confirmed
        .new_branch
        .as_deref()
        .unwrap_or(&review.binding.branch);
    if let Some(config) = config {
        let expected = if confirmed.new_branch.is_some() {
            "0".repeat(review.binding.head.len())
        } else {
            review.binding.head.clone()
        };
        if let Err(error) = repo.update_ref(
            branch,
            &confirmed.commit,
            &expected,
            &confirmed.message,
            config,
        ) {
            if matches!(error, STALE | "turn_commit_branch_exists") {
                review.confirmed = None;
                state.save(review)?;
            }
            return Err(error);
        }
    }
    if confirmed.new_branch.is_none()
        && repo.is_checked_out(&review.binding.branch)?
        && repo.tip(branch)?.as_deref() == Some(&confirmed.commit)
    {
        repo.update_index(&review.binding.head, &confirmed.commit)?;
    }
    let output = result(review, confirmed);
    review.confirmed.as_mut().unwrap().applied = true;
    state.save(review)?;
    Ok(output)
}

// A lost reply uses the same saved commit ID. If Git already moved the ref,
// only the native two-tree index merge may remain.
fn resume(
    state: &State<'_>,
    workspace: &Path,
    images: &Images,
    review: &mut Review,
) -> Result<Value> {
    let confirmed = review.confirmed.as_ref().ok_or(UNAVAILABLE)?;
    if confirmed.applied {
        return Ok(result(review, confirmed));
    }
    let repo = Repository::open(workspace, state.dir)?;
    let branch = confirmed
        .new_branch
        .as_deref()
        .unwrap_or(&review.binding.branch);
    if repo.tip(branch)?.as_deref() == Some(&confirmed.commit) {
        return publish(state, &repo, review, None);
    }
    if repo.binding != review.binding {
        return Err(STALE);
    }
    let candidate = repo.candidate(images)?;
    if candidate.tree != review.tree {
        return Err(STALE);
    }
    publish(state, &repo, review, Some(&candidate.config))
}

pub(super) fn prepare(workspace: &Path, dir: &Path, images: &Images) -> Result<Value> {
    let state = State::open(workspace, dir)?;
    let old = state.load()?;
    if let Some(mut r) = old
        && r.confirmed.is_some()
    {
        return resume(&state, workspace, images, &mut r);
    }
    let repo = Repository::open(workspace, state.dir)?;
    let candidate = repo.candidate(images)?;
    let review = Review {
        id: octos_core::ui_protocol::TurnId::new().0.to_string(),
        binding: repo.binding.clone(),
        tree: candidate.tree,
        confirmed: None,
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
    if let Some(confirmed) = &review.confirmed {
        if confirmed.message != message || confirmed.new_branch.as_deref() != new_branch {
            return Err(STALE);
        }
        return resume(&state, workspace, images, &mut review);
    }
    if message.trim().is_empty() || message.len() > 4096 || message.contains('\0') {
        return Err("turn_commit_invalid_message");
    }
    let repo = Repository::open(workspace, dir)?;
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
    publish_objects(&repo)?;
    review.confirmed = Some(ConfirmedCommit {
        commit,
        message: message.to_owned(),
        new_branch: new_branch.map(str::to_owned),
        applied: false,
    });
    state.save(&review)?;
    publish(&state, &repo, &mut review, Some(&candidate.config))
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
        git("pack-refs --all");
        fs::write(root.join("owned"), "turn").unwrap();
        let after = FileImage::File {
            content: "turn".into(),
            executable: false,
        };
        let images = Images::from([("owned".into(), (FileImage::Absent, after))]);
        let parent = git("rev-parse HEAD");
        fs::write(root.join("other"), "staged").unwrap();
        git("add other");
        let review = prepare(root, state, &images).unwrap();
        let id = review["review_id"].as_str().unwrap();
        let confirm = || apply(root, state, &images, id, "message", None);
        let lock = root.join(".git/index.lock");
        fs::write(&lock, "independent Git writer").unwrap();
        assert_eq!(confirm(), Err(UNAVAILABLE));
        fs::remove_file(lock).unwrap();
        let published = git("rev-parse HEAD").trim().to_owned();
        let receipt = prepare(root, state, &images).unwrap();
        assert_eq!(receipt["commit"], published);
        assert_eq!(git("log -1 --format=%s").trim(), "message");
        assert_eq!(git("diff --cached --name-only").trim(), "other");
        for reference in ["HEAD", "main"] {
            assert_eq!(git(&format!("rev-parse {reference}@{{1}}")), parent);
            assert_eq!(
                git(&format!("reflog show -1 --format=%gs {reference}")).trim(),
                "commit: message"
            );
        }
        assert_eq!(confirm().unwrap(), receipt);
    }
}

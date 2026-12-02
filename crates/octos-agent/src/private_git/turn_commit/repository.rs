//! Build the reviewed tree in a private object directory and private indexes.
//! The workspace object database is a read-only alternate for these commands.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{PrivateGitDir, ProjectHead, is_object_id};
use super::config::GitConfig;
use super::files::{directory, maybe_read};
use super::{FileImage, Images, Result, UNAVAILABLE};

pub(super) const STALE: &str = "turn_commit_stale";
pub(super) const INDEX_LIMIT: usize = 64 * 1024 * 1024;
const PATCH_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(super) struct Binding {
    pub branch: String,
    pub head: String,
}

pub(super) struct Repository {
    private: PrivateGitDir,
    executable: PathBuf,
    pub git: File,
    work: File,
    pub binding: Binding,
    pub index: PathBuf,
    pub objects: PathBuf,
    source_objects: PathBuf,
    private_worktree: PathBuf,
}

pub(super) struct Candidate {
    pub tree: String,
    pub files: Vec<Value>,
    pub config: GitConfig,
}

pub(super) fn run(
    mut cmd: Command,
    args: &[&str],
    input: Option<&[u8]>,
    limit: usize,
) -> Result<Vec<u8>> {
    if let Some(input) = input {
        let mut file = tempfile::tempfile_in(cmd.get_current_dir().ok_or(UNAVAILABLE)?)
            .map_err(|_| UNAVAILABLE)?;
        file.write_all(input)
            .and_then(|()| file.rewind())
            .map_err(|_| UNAVAILABLE)?;
        cmd.stdin(file);
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.args(args);
    read_child(cmd, 15, move |stdout, _| {
        let mut bytes = Vec::new();
        stdout
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| UNAVAILABLE)?;
        (bytes.len() <= limit).then_some(bytes).ok_or(UNAVAILABLE)
    })
}

fn read_child<T: Send + 'static>(
    mut cmd: Command,
    seconds: u64,
    read: impl FnOnce(ChildStdout, Option<ChildStdin>) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut child = cmd
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| UNAVAILABLE)?;
    let stdout = child.stdout.take().ok_or(UNAVAILABLE)?;
    let stdin = child.stdin.take();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read(stdout, stdin));
    });
    let result = (|| {
        let output = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .map_err(|_| UNAVAILABLE)?;
        loop {
            if let Some(status) = child.try_wait().map_err(|_| UNAVAILABLE)? {
                return Ok((output, status.success()));
            }
            if std::time::Instant::now() >= deadline {
                return Err(UNAVAILABLE);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    })();
    match result {
        Ok((output, success)) => {
            output.and_then(|value| success.then_some(value).ok_or(UNAVAILABLE))
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

impl Repository {
    pub fn open(workspace: &Path, state_dir: &Path) -> Result<Self> {
        if !workspace.is_absolute() {
            return Err(UNAVAILABLE);
        }
        let path = workspace.join(".git");
        if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return Err("turn_commit_no_repo");
        }
        let git = directory(&path)?;
        let work = directory(workspace)?;
        // Linked worktrees, merge state, and external object stores have
        // additional authority and ref ownership rules outside v1.
        for entry in [
            "worktrees",
            "commondir",
            "reftable",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "BISECT_START",
            "objects/info/alternates",
            "objects/info/http-alternates",
            "info/grafts",
            "shallow",
        ] {
            match fs::symlink_metadata(path.join(entry)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(UNAVAILABLE),
            }
        }
        if maybe_read(&git, Path::new("info/attributes"), PATCH_LIMIT)?
            .is_some_and(|(b, _)| !b.is_empty())
        {
            return Err(UNAVAILABLE);
        }
        let object_dir = rustix::fs::openat(
            &git,
            "objects",
            rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::RDONLY,
            rustix::fs::Mode::empty(),
        )
        .map_err(|_| UNAVAILABLE)?;
        let object_dir = File::from(object_dir);
        let raw_head = maybe_read(&git, Path::new("HEAD"), 1024)?
            .ok_or(UNAVAILABLE)?
            .0;
        let refname = std::str::from_utf8(&raw_head)
            .map_err(|_| UNAVAILABLE)?
            .trim_end()
            .strip_prefix("ref: ")
            .ok_or(UNAVAILABLE)?;
        let branch = refname.strip_prefix("refs/heads/").ok_or(UNAVAILABLE)?;
        if !safe_ref_path(branch) {
            return Err(UNAVAILABLE);
        }
        let tip = read_tip(&git, branch)?.ok_or(UNAVAILABLE)?;
        let binding = Binding {
            branch: branch.to_owned(),
            head: tip.clone(),
        };
        let private = PrivateGitDir::isolate(
            workspace,
            path,
            ProjectHead::Branch(refname.to_owned()),
            Some(tip),
            Some(state_dir),
        )
        .map_err(|_| UNAVAILABLE)?;
        let executable = which::which("git")
            .map_err(|_| UNAVAILABLE)?
            .canonicalize()
            .map_err(|_| UNAVAILABLE)?;
        if executable.starts_with(workspace) {
            return Err(UNAVAILABLE);
        }
        let (raw, _) = maybe_read(&git, Path::new("index"), INDEX_LIMIT)?.ok_or(UNAVAILABLE)?;
        let index = private.dir.path().join("working-index");
        fs::write(&index, &raw).map_err(|_| UNAVAILABLE)?;
        let objects = private.dir.path().join("objects");
        let source_objects = private.dir.path().join("source-objects");
        if std::env::join_paths([&source_objects]).is_err() {
            return Err(UNAVAILABLE);
        }
        super::files::snapshot_objects(&object_dir, &source_objects)?;
        let private_worktree = private.dir.path().join("worktree");
        fs::create_dir(&private_worktree).map_err(|_| UNAVAILABLE)?;
        let repo = Self {
            work,
            git,
            private,
            executable,
            binding,
            index,
            objects,
            source_objects,
            private_worktree,
        };
        run(
            repo.command(&repo.index),
            &["check-ref-format", refname],
            None,
            0,
        )?;
        if run(
            repo.command(&repo.index),
            &["cat-file", "-t", &repo.binding.head],
            None,
            16,
        )? != b"commit\n"
        {
            return Err(UNAVAILABLE);
        }
        Ok(repo)
    }

    pub(super) fn command(&self, index: &Path) -> Command {
        let mut cmd = self.private.command_with_git(&self.executable);
        cmd.current_dir(&self.private_worktree)
            .env("GIT_WORK_TREE", &self.private_worktree)
            .env("GIT_INDEX_FILE", index)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.source_objects)
            .env("GIT_LITERAL_PATHSPECS", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C")
            .env("GIT_ALLOW_PROTOCOL", "");
        cmd
    }

    fn oid(&self, args: &[&str], index: &Path, input: Option<&[u8]>) -> Result<String> {
        let bytes = run(self.command(index), args, input, 80)?;
        let oid = std::str::from_utf8(&bytes)
            .map_err(|_| UNAVAILABLE)?
            .trim_end();
        is_object_id(oid).then(|| oid.to_owned()).ok_or(UNAVAILABLE)
    }

    fn entry(&self, image: &FileImage) -> Result<Option<String>> {
        match image {
            FileImage::Absent => Ok(None),
            FileImage::File {
                content,
                executable,
            } => {
                if content.contains('\0') {
                    return Err(UNAVAILABLE);
                }
                let oid = self.oid(
                    &["hash-object", "--no-filters", "-w", "--stdin"],
                    &self.index,
                    Some(content.as_bytes()),
                )?;
                Ok(Some(format!(
                    "{} {oid}",
                    if *executable { "100755" } else { "100644" }
                )))
            }
        }
    }

    fn verify_attrs(&self, path: &str) -> Result<()> {
        // check-attr is the only command that needs any worktree data. Mirror
        // the ancestor attribute files through our confined descriptor walk;
        // the child gets neither the workspace as cwd nor its symlinks.
        for parent in Path::new(path).ancestors().skip(1) {
            let rel = parent.join(".gitattributes");
            let copy = self.private_worktree.join(&rel);
            if !copy.exists()
                && let Some((attrs, _)) = maybe_read(&self.work, &rel, PATCH_LIMIT)?
            {
                fs::create_dir_all(self.private_worktree.join(parent)).map_err(|_| UNAVAILABLE)?;
                fs::write(copy, attrs).map_err(|_| UNAVAILABLE)?;
            }
        }
        for cached in [false, true] {
            let mut args = vec!["check-attr", "-z"];
            if cached {
                args.push("--cached");
            }
            args.extend([
                "filter",
                "text",
                "eol",
                "working-tree-encoding",
                "ident",
                "crlf",
                "--",
                path,
            ]);
            let mut command = self.command(&self.index);
            command.env_remove("GIT_ATTR_NOSYSTEM");
            let data = run(command, &args, None, 16 * 1024)?;
            let mut fields = data.split_terminator_zero();
            for _ in 0..6 {
                if fields.next() != Some(path.as_bytes())
                    || fields.next().is_none()
                    || !matches!(fields.next(), Some(b"unspecified" | b"unset"))
                {
                    return Err(UNAVAILABLE);
                }
            }
            if fields.next().is_some() {
                return Err(UNAVAILABLE);
            }
        }
        Ok(())
    }

    fn index_rows(&self, index: &Path) -> Result<Vec<u8>> {
        run(
            self.command(index),
            &["ls-files", "--stage", "-v", "-z"],
            None,
            INDEX_LIMIT,
        )
    }

    pub fn candidate(&self, images: &Images) -> Result<Candidate> {
        let config = self.config()?;
        let branch_index = self.private.dir.path().join("branch-index");
        let head = &self.binding.head;
        run(self.command(&branch_index), &["read-tree", head], None, 0)?;
        let index_rows = self.index_rows(&self.index)?;
        let staged = index_entries(&index_rows)?;
        let mut edits = Vec::new();
        let mut names = BTreeSet::new();
        for (p, (before, after)) in images {
            if before == after {
                continue;
            }
            if names.len() == 100 {
                return Err(UNAVAILABLE);
            }
            let path = p.to_str().ok_or(UNAVAILABLE)?;
            if !safe_file_path(path) {
                return Err(UNAVAILABLE);
            }
            self.verify_attrs(path)?;
            let before = self.entry(before)?;
            let parent = run(
                self.command(&branch_index),
                &["ls-tree", "-z", head, "--", path],
                None,
                8192,
            )?;
            let expected = before.as_ref().map_or_else(String::new, |e| {
                let (mode, id) = e
                    .split_once(' ')
                    .expect("Git entry contains mode and object ID");
                format!("{mode} blob {id}\t{path}\0")
            });
            let disk = maybe_read(&self.work, p, 256 * 1024)?;
            let matches = match (after, disk) {
                (FileImage::Absent, None) => true,
                (
                    FileImage::File {
                        content,
                        executable,
                    },
                    Some((bytes, mode)),
                ) => content.as_bytes() == bytes && *executable == (mode & 0o100 != 0),
                _ => false,
            };
            let index_entry = before.as_ref().map(|entry| format!("H {entry} 0"));
            if parent != expected.as_bytes()
                || !matches
                || staged.get(path.as_bytes()).copied() != index_entry.as_deref().map(str::as_bytes)
            {
                return Err(STALE);
            }
            let next = self.entry(after)?;
            append_index_entry(&mut edits, path, next.as_deref(), head.len());
            names.insert(path);
        }
        if names.is_empty() {
            return Err("turn_commit_no_changes");
        }
        run(
            self.command(&branch_index),
            &["update-index", "-z", "--index-info"],
            Some(&edits),
            0,
        )?;
        let tree = self.oid(&["write-tree"], &branch_index, None)?;
        let changed = run(
            self.command(&branch_index),
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "--name-only",
                "-z",
                head,
                &tree,
            ],
            None,
            PATCH_LIMIT,
        )?;
        if changed.split_terminator_zero().collect::<BTreeSet<_>>()
            != names.iter().map(|n| n.as_bytes()).collect()
        {
            return Err(STALE);
        }
        // Git's two-tree merge rejects overlapping staged changes, including
        // directory/file conflicts. Use only the private index during review.
        run(
            self.command(&self.index),
            &["read-tree", "-i", "-m", head, &tree],
            None,
            0,
        )
        .map_err(|_| STALE)?;
        let mut files = Vec::new();
        let mut left = PATCH_LIMIT;
        for path in names {
            let bytes = run(
                self.command(&branch_index),
                &[
                    "diff-tree",
                    "-r",
                    "-p",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--full-index",
                    "--no-color",
                    "--text",
                    head,
                    &tree,
                    "--",
                    path,
                ],
                None,
                left,
            )?;
            if bytes.is_empty() {
                return Err(UNAVAILABLE);
            }
            left -= bytes.len();
            files.push(
                json!({"path":path,"patch":String::from_utf8(bytes).map_err(|_|UNAVAILABLE)?}),
            );
        }
        Ok(Candidate {
            tree,
            files,
            config,
        })
    }

    pub fn make_commit(&self, candidate: &Candidate, message: &str) -> Result<String> {
        let GitConfig { name, email, .. } = &candidate.config;
        let mut command = self.command(&self.index);
        let date = format!("@{} +0000", chrono::Utc::now().timestamp());
        for k in ["AUTHOR", "COMMITTER"] {
            command
                .env(format!("GIT_{k}_NAME"), name)
                .env(format!("GIT_{k}_EMAIL"), email)
                .env(format!("GIT_{k}_DATE"), &date);
        }
        let output = run(
            command,
            &["commit-tree", &candidate.tree, "-p", &self.binding.head],
            Some(message.as_bytes()),
            80,
        )?;
        let id = std::str::from_utf8(&output)
            .map_err(|_| UNAVAILABLE)?
            .trim_end();
        is_object_id(id).then(|| id.to_owned()).ok_or(UNAVAILABLE)
    }

    /// Give Git only the destination ref directory. Its configuration, hooks,
    /// and object lookup still come from the private Git directory. Git appends
    /// to the real reflogs through pinned ordinary files.
    pub fn update_ref(
        &self,
        branch: &str,
        commit: &str,
        expected: &str,
        message: &str,
        config: &GitConfig,
    ) -> Result<()> {
        let reference = format!("refs/heads/{branch}");
        let entry = super::files::Entry::at(&self.git, Path::new(&reference), true)
            .map_err(|_| UNAVAILABLE)?;
        let private = self.private.dir.path();
        let parent = Path::new(&reference).parent().ok_or(UNAVAILABLE)?;
        fs::remove_dir_all(private.join("refs/heads")).map_err(|_| UNAVAILABLE)?;
        let link = private.join(parent);
        fs::create_dir_all(link.parent().ok_or(UNAVAILABLE)?).map_err(|_| UNAVAILABLE)?;
        std::os::unix::fs::symlink(super::files::file_path(&entry.parent)?, link)
            .map_err(|_| UNAVAILABLE)?;
        // Git reads packed refs as data from the private directory. Once it
        // holds the loose ref lock, compare this snapshot with the live file
        // in case a concurrent pack-refs pruned a newly updated loose ref.
        let packed = maybe_read(&self.git, Path::new("packed-refs"), 16 * 1024 * 1024)?;
        if let Some((bytes, _)) = &packed {
            fs::write(private.join("packed-refs"), bytes).map_err(|_| UNAVAILABLE)?;
        }
        let mut logs = Vec::new();
        let branch_log = Path::new("logs").join(&reference);
        let mut paths = vec![branch_log.as_path()];
        if branch == self.binding.branch {
            paths.push(Path::new("logs/HEAD"));
        }
        for path in paths {
            if let Some(log) =
                super::files::Entry::open_reflog(&self.git, path, config.create_reflogs)?
            {
                let link = private.join(path);
                fs::create_dir_all(link.parent().ok_or(UNAVAILABLE)?).map_err(|_| UNAVAILABLE)?;
                std::os::unix::fs::symlink(super::files::file_path(&log)?, link)
                    .map_err(|_| UNAVAILABLE)?;
                logs.push(log);
            }
        }
        let mut command = self.command(&self.index);
        command
            .env("GIT_COMMITTER_NAME", &config.name)
            .env("GIT_COMMITTER_EMAIL", &config.email);
        let reason = format!(
            "commit: {}",
            message.trim().lines().next().unwrap_or_default()
        );
        let git = self.git.try_clone().map_err(|_| UNAVAILABLE)?;
        let checked_out = self.binding.branch.clone();
        let update = format!("update {reference} {commit} {expected}\nprepare\n");
        command
            .args(["update-ref", "--no-deref", "-m", &reason, "--stdin"])
            .stdin(Stdio::piped());
        let updated = read_child(command, 15, move |stdout, stdin| {
            let mut stdin = stdin.ok_or(UNAVAILABLE)?;
            stdin
                .write_all(update.as_bytes())
                .map_err(|_| UNAVAILABLE)?;
            let mut reply = String::new();
            let mut output = BufReader::new(stdout);
            output.read_line(&mut reply).map_err(|_| UNAVAILABLE)?;
            if reply != "prepare: ok\n" {
                return Err(UNAVAILABLE);
            }
            if !is_checked_out(&git, &checked_out)?
                || maybe_read(&git, Path::new("packed-refs"), 16 * 1024 * 1024)? != packed
            {
                // EOF aborts the prepared Git transaction and releases the ref lock.
                return Err(STALE);
            }
            stdin.write_all(b"commit\n").map_err(|_| UNAVAILABLE)?;
            drop(stdin);
            reply.clear();
            output.read_line(&mut reply).map_err(|_| UNAVAILABLE)?;
            (reply == "commit: ok\n").then_some(()).ok_or(UNAVAILABLE)
        });
        match updated {
            Ok(_) => Ok(()),
            Err(STALE) => Err(STALE),
            Err(_) => match self.tip(branch)? {
                Some(tip) if tip == commit => Ok(()),
                Some(_) if expected.bytes().all(|b| b == b'0') => Err("turn_commit_branch_exists"),
                tip if tip.as_deref() != Some(expected) && !expected.bytes().all(|b| b == b'0') => {
                    Err(STALE)
                }
                _ => Err(UNAVAILABLE),
            },
        }
    }

    pub fn update_index(&self, branch: &str, old: &str, new: &str) -> Result<()> {
        if !is_checked_out(&self.git, branch)? || self.tip(branch)?.as_deref() != Some(new) {
            return Ok(());
        }
        let git_path = super::files::file_path(&self.git)?;
        let refs = PrivateGitDir::isolate(
            &self.private.work_tree,
            self.private.project_git.clone(),
            ProjectHead::Branch(format!("refs/heads/{branch}")),
            Some(new.to_owned()),
            Some(self.private.dir.path()),
        )
        .map_err(|_| UNAVAILABLE)?;
        let mut verify = self.command(&self.index);
        // HEAD is per checkout. Use its real directory for the native lock
        // and the private common directory for Git's configuration and refs.
        verify
            .env("GIT_DIR", &git_path)
            .env("GIT_COMMON_DIR", refs.dir.path())
            .args(["update-ref", "--no-deref", "--stdin"])
            .stdin(Stdio::piped());
        let merge = self.command(&git_path.join("index"));
        let git = self.git.try_clone().map_err(|_| UNAVAILABLE)?;
        let (name, old, new) = (branch.to_owned(), old.to_owned(), new.to_owned());
        let updated = read_child(verify, 30, move |stdout, stdin| {
            let mut lock = stdin.ok_or(UNAVAILABLE)?;
            write!(lock, "verify HEAD {new}\nprepare\n").map_err(|_| UNAVAILABLE)?;
            let mut reply = String::new();
            BufReader::new(stdout)
                .read_line(&mut reply)
                .map_err(|_| UNAVAILABLE)?;
            if reply != "prepare: ok\n" {
                return Err(UNAVAILABLE);
            }
            // Keep HEAD locked through read-tree's own live index lock. EOF
            // aborts the verify-only ref transaction and releases HEAD.lock.
            if is_checked_out(&git, &name)?
                && read_tip(&git, &name)?.as_deref() == Some(new.as_str())
            {
                run(merge, &["read-tree", "-i", "-m", &old, &new], None, 0)?;
            }
            Ok(())
        });
        match updated {
            Err(UNAVAILABLE) if !is_checked_out(&self.git, branch)? => Ok(()),
            result => result,
        }
    }

    pub fn tip(&self, branch: &str) -> Result<Option<String>> {
        read_tip(&self.git, branch)
    }
}

trait NulFields {
    fn split_terminator_zero(&self) -> impl Iterator<Item = &[u8]>;
}
impl NulFields for [u8] {
    fn split_terminator_zero(&self) -> impl Iterator<Item = &[u8]> {
        self.split(|b| *b == 0).filter(|f| !f.is_empty())
    }
}
fn index_entries(rows: &[u8]) -> Result<BTreeMap<&[u8], &[u8]>> {
    let mut entries = BTreeMap::new();
    for row in rows.split_terminator_zero() {
        let tab = row.iter().position(|b| *b == b'\t').ok_or(UNAVAILABLE)?;
        if entries.insert(&row[tab + 1..], &row[..tab]).is_some() {
            return Err(UNAVAILABLE);
        }
    }
    Ok(entries)
}

impl Repository {
    pub fn validate_new_branch(&self, name: &str) -> Result<()> {
        let invalid = "turn_commit_invalid_branch";
        let full = format!("refs/heads/{name}");
        if !safe_ref_path(name) || name.starts_with('-') || name == "HEAD" {
            return Err(invalid);
        }
        run(
            self.command(&self.index),
            &["check-ref-format", &full],
            None,
            0,
        )
        .map_err(|_| invalid)?;
        // A loose ancestor ref or existing ref namespace also occupies the
        // destination. Detect both without following a repository symlink.
        match super::files::Entry::at(&self.git, Path::new(&full), false) {
            Ok(entry) => match rustix::fs::statat(
                &entry.parent,
                &entry.name,
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            ) {
                Ok(_) => return Err("turn_commit_branch_exists"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err(UNAVAILABLE),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
                return Err("turn_commit_branch_exists");
            }
            Err(_) => return Err(UNAVAILABLE),
        }
        if self.tip(name)?.is_some() {
            return Err("turn_commit_branch_exists");
        }
        if let Some((bytes, _)) = maybe_read(&self.git, Path::new("packed-refs"), 16 * 1024 * 1024)?
        {
            let down = format!("{full}/");
            for s in std::str::from_utf8(&bytes)
                .map_err(|_| UNAVAILABLE)?
                .lines()
                .filter_map(|l| l.split_once(' ').map(|(_, name)| name))
            {
                if s.starts_with(&down)
                    || full
                        .strip_prefix(s)
                        .is_some_and(|rest| rest.starts_with('/'))
                {
                    return Err("turn_commit_branch_exists");
                }
            }
        }
        Ok(())
    }
}

fn append_index_entry(buffer: &mut Vec<u8>, path: &str, entry: Option<&str>, hash_length: usize) {
    if let Some(entry) = entry {
        buffer.extend_from_slice(entry.as_bytes())
    } else {
        write!(buffer, "0 {}", "0".repeat(hash_length)).expect("write to Vec")
    }
    write!(buffer, "\t{path}\0").expect("write to Vec");
}

fn is_checked_out(git: &File, branch: &str) -> Result<bool> {
    let head = maybe_read(git, Path::new("HEAD"), 1024)?
        .ok_or(UNAVAILABLE)?
        .0;
    Ok(head.trim_ascii_end() == format!("ref: refs/heads/{branch}").as_bytes())
}

fn read_tip(git: &File, branch: &str) -> Result<Option<String>> {
    let name = format!("refs/heads/{branch}");
    if let Some((bytes, _)) = maybe_read(git, Path::new(&name), 128)? {
        let oid = std::str::from_utf8(&bytes)
            .map_err(|_| UNAVAILABLE)?
            .trim_end();
        return is_object_id(oid)
            .then(|| Some(oid.to_owned()))
            .ok_or(UNAVAILABLE);
    }
    if let Some((bytes, _)) = maybe_read(git, Path::new("packed-refs"), 16 * 1024 * 1024)? {
        for row in std::str::from_utf8(&bytes)
            .map_err(|_| UNAVAILABLE)?
            .lines()
        {
            if let Some((oid, refname)) = row.split_once(' ')
                && refname == name
            {
                return is_object_id(oid)
                    .then(|| Some(oid.to_owned()))
                    .ok_or(UNAVAILABLE);
            }
        }
    }
    Ok(None)
}

// This is also the guard before projecting HEAD into the private Git directory.
// Git's complete ref syntax is checked before creating any user-named branch.
pub(super) fn safe_ref_path(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 240
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && name.split('/').all(|c| {
            !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock") && !c.contains("..")
        })
}

pub(super) fn safe_file_path(path: &str) -> bool {
    !(path.is_empty()
        || path.starts_with('/')
        || path.contains(['\\', '\0'])
        || path
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s.eq_ignore_ascii_case(".git"))
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_))))
}

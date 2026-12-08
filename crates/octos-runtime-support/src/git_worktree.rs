//! Shared `git worktree` plumbing for worktree-isolated task workers.
//!
//! Lifted (in spirit) from the spawn-tool worktree mechanism in
//! `octos-agent`'s `tools/spawn.rs` into the leaf `octos-core` crate so
//! `octos-fleet-worker`'s pool can allocate a REAL `git worktree` of a
//! controller repository for each fleet task WITHOUT taking a dependency on
//! `octos-agent`. This module is purely ADDITIVE: `spawn.rs` keeps its own
//! (heavily reviewed) copy and is deliberately NOT rewired onto this module,
//! so lifting the helpers here cannot regress that path. A later PR may dedupe.
//!
//! # SECURITY — a worktree worker is a COHERENT full-trust worker
//!
//! A worktree worker runs ONLY when the operator granted the task a COHERENT
//! full-trust grant — `FsGrant::Host` AND `NetworkGrant::Full` (the pool gate;
//! projected fresh per attempt). This removes the trust GRADIENT that made the
//! parked design fragile: full FS write (the sandbox's `repo_git_write` — see
//! [`octos_agent::sandbox::SandboxConfig::repo_git_write`]) lets a worker bridge
//! ANY lesser network fence (host `AF_UNIX` sockets survive `--unshare-net`; a
//! planted `.git` filter runs on a controller git op), so a `Host-FS +
//! restricted-network` worker is NOT truly isolated. Rather than fence deeper
//! (whack-a-mole), the worktree path REQUIRES full network too — then bridging
//! gains the worker nothing (it already has full network), and the coarse
//! operator grant IS the trust decision. This drops the parked
//! `.git`-write-with-hook/config-deny-fence: a full-trust worker already has the
//! whole FS + network, so micro-carving `.git` bought nothing. (A
//! network-ISOLATED worktree worker WOULD need that deny-fence — a DEFERRED
//! follow-up; v1's worktree = a full-permission worker.)
//!
//! Two dissolutions keep even a full-trust worker from escalating the CONTROLLER
//! (the trusted daemon, a HIGHER trust level than the worker):
//!
//! - **(a) controller-side git hardening:** EVERY controller-side git op
//!   (worktree add/remove/prune, ref reads) goes through [`git_command`], which
//!   (1) invokes an ABSOLUTE `git` ([`GIT_BIN`], never `$PATH` — so a
//!   worker-planted `git` in a controller-`$PATH` dir is never run), (2) STRIPS
//!   provider/API-key + injection env vars ([`crate::env_hygiene`] — so no
//!   controller secret is inherited), and (3) sets hooks
//!   (`core.hooksPath=<null device>`), fsmonitor (`core.fsmonitor=`), and
//!   global/system config
//!   (`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_SYSTEM=<null device>`) to empty, so no
//!   hook/fsmonitor fires and no global/system-config `filter.*` runs on a
//!   controller op. The null device is [`NULL_DEVICE`] — `/dev/null`, or `NUL`
//!   on Windows.
//! - **(b) no host-side checkout + in-sandbox populate/commit:** every controller
//!   `git worktree add` uses `--no-checkout`, so a worker-planted LOCAL
//!   `.git/config` `filter.*.smudge` never runs host-side as the daemon. The
//!   worker POPULATES its working tree ([`worktree_populate_command`],
//!   `git reset --hard`) and lands the deliverable ([`deliverable_commit_command`])
//!   INSIDE its own sandbox, so a planted clean/smudge filter or hook runs at the
//!   WORKER's grant — contained, never host-side.
//!
//! Containing a planted filter says where it runs, not what it does to the
//! files. So the checkout a commit is VERIFIED in is not a worktree of the task
//! repository at all: [`clean_checkout_command`] makes it a repository of its
//! own that borrows only the object store, and no configuration, attribute
//! file or hook a worker can write is read there.
//!
//! The worker can still create/move/**delete any ref** — the `fleet/<fleet>/
//! <task>` namespace is a CONVENTION, not a sandbox fence. RESIDUAL (narrow,
//! accepted): a user who LATER manually checks out an untrusted `fleet/*` branch
//! with their own (unmasked) filters runs whatever it committed — the standard
//! untrusted-branch review risk, outside this sandbox's scope.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use eyre::{Result, WrapErr, eyre};

/// The platform's null device: a path that can never be a directory and never
/// holds config. `/dev/null` on Unix, `NUL` on Windows — a reserved device name,
/// so it is the exact analogue.
///
/// On Windows the old hardcoded `/dev/null` did still mask config and hooks, but
/// only by ACCIDENT: it is not the null device there, merely a path that happens
/// not to exist. That is a property of the filesystem, not a guarantee — create
/// `C:\dev\null` and the fence silently opens. `NUL` cannot be a directory or a
/// readable config no matter what is on disk.
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";

/// `-c core.hooksPath=<null device>`: disables ALL git hooks for a
/// controller-side invocation (the null device can never be a hooks directory,
/// so no hook is ever found). One part of the code-exec fence — see the module
/// note and [`git_command`].
#[cfg(not(windows))]
const NO_HOOKS: &str = "core.hooksPath=/dev/null";
#[cfg(windows)]
const NO_HOOKS: &str = "core.hooksPath=NUL";

/// `-c core.fsmonitor=`: override any worker-set local `core.fsmonitor` to EMPTY
/// so no fsmonitor hook program can run on a controller-side git op (defensive
/// belt — these ops don't scan the index, but override unconditionally).
const NO_FSMONITOR: &str = "core.fsmonitor=";

/// Candidate absolute `git` paths, most-preferred first. Every entry MUST be a
/// location a fleet worker cannot write to (see [`GIT_BIN`]).
///
/// On Windows the analogue of `/usr/bin` is `%ProgramFiles%\Git`, which requires
/// Administrator to write. `%LOCALAPPDATA%\Programs\Git` — where Git for Windows
/// installs in per-user mode — is deliberately EXCLUDED for exactly the reason
/// Homebrew is on Unix: it is user-writable, which is the plant vector. A host
/// with only a per-user git therefore fails closed (git not found) rather than
/// running a binary the worker could have replaced.
#[cfg(not(windows))]
const GIT_CANDIDATES: &[&str] = &["/usr/bin/git", "/bin/git"];
#[cfg(windows)]
const GIT_CANDIDATES: &[&str] = &[
    r"C:\Program Files\Git\cmd\git.exe",
    r"C:\Program Files\Git\bin\git.exe",
    r"C:\Program Files (x86)\Git\cmd\git.exe",
    r"C:\Program Files (x86)\Git\bin\git.exe",
];

/// Absolute path to the `git` binary, resolved ONCE from NON-worker-writable
/// system locations — NEVER via `$PATH`. A fleet worker's NATIVE tools have
/// full-FS (`FilesystemScope::Host`) write, so a bare `git` (PATH-resolved) would
/// let it plant a fake `git` earlier in the controller's `$PATH` (or in a
/// user-writable dir like `/opt/homebrew/bin`) and have the CONTROLLER, running
/// UNSANDBOXED, execute it. Pin to [`GIT_CANDIDATES`] (root-owned / SIP-protected
/// on Unix, Administrator-only on Windows — not worker-writable); the fallback
/// stays ABSOLUTE so there is never a `$PATH` lookup. Mirrors the timeout-kill's
/// `KILL_BIN`/`PS_BIN`. (Homebrew/`/usr/local` are deliberately NOT candidates —
/// they are user/daemon-writable, which is exactly the plant vector.)
static GIT_BIN: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| {
    GIT_CANDIDATES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        // Keep the fallback ABSOLUTE: a missing git must fail as "cannot spawn
        // this exact path", never degrade into a `$PATH` lookup.
        .unwrap_or_else(|| PathBuf::from(GIT_CANDIDATES[0]))
});

/// Build the base `git -C <repo> …` command with the controller-side code-exec
/// AND secret-exfiltration hardening applied, so a lower-trust worker cannot
/// hijack a CONTROLLER-side git op running OUTSIDE the sandbox:
///
/// - **binary**: an ABSOLUTE `git` ([`GIT_BIN`]), never `$PATH`-resolved, so a
///   worker-planted `git` in a controller-`$PATH` dir is never invoked.
/// - **env**: provider/API-key + injection vars are STRIPPED
///   ([`crate::env_hygiene::sanitize_git_command_env`]) so even a config-driven
///   exec could not read a controller secret (defense in depth).
/// - **hooks**: `-c core.hooksPath=/dev/null` — no hook fires on any controller
///   op (`worktree add`'s post-checkout, etc.).
/// - **fsmonitor**: `-c core.fsmonitor=` — a worker-set local fsmonitor program
///   is overridden to empty (belt).
/// - **global** and **system** config: masked to `/dev/null` via
///   `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM`, so a worker that wrote a
///   `~/.gitconfig` (or `/etc/gitconfig`) `filter.*` can't influence a controller
///   op either.
///
/// The worker's OWN deliverable commit deliberately does NOT go through this
/// builder — it runs INSIDE the worker's sandbox (dissolution (b)) so a planted
/// local-config filter runs at the worker's (contained) network grant. EVERY
/// controller-side git invocation MUST go through this builder.
fn git_command(repo: &Path) -> Command {
    let mut cmd = Command::new(&*GIT_BIN);
    cmd.arg("-C")
        .arg(repo)
        .arg("-c")
        .arg(NO_HOOKS)
        .arg("-c")
        .arg(NO_FSMONITOR);
    // Strip EVERY provider secret (heuristic + runtime-registered, e.g.
    // `VERTEX_SA_JSON`) + injection var from the inherited controller env — the
    // SAME set the worker-sandboxed git ops strip. Done BEFORE re-applying the
    // git-specific env below, so those overrides can never be stripped.
    crate::env_hygiene::sanitize_git_command_env(&mut cmd);
    cmd.env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .env("GIT_CONFIG_SYSTEM", NULL_DEVICE);
    cmd
}

/// Whether `dir` is inside a git work tree. A convenience over [`probe_git_repo`]
/// that treats ANY probe failure (missing binary, permission error) the same as
/// "not a repo" — use [`probe_git_repo`] where a probe error must be
/// distinguished from a confirmed non-repo (the pool does, so it never runs a
/// REAL repo in scratch mode just because the probe failed).
pub fn is_git_repo(dir: &Path) -> bool {
    probe_git_repo(dir).unwrap_or(false)
}

/// Probe whether `dir` is inside a git work tree, DISTINGUISHING a confirmed
/// non-repo from a probe ERROR (MEDIUM #7):
///
/// - `Ok(true)` — git confirms `dir` is inside a work tree.
/// - `Ok(false)` — a DEFINITE negative: the root is absent, or git ran and said
///   "not a git repository" (or printed `false` for a bare `.git`). Scratch
///   fallback is correct.
/// - `Err(_)` — the probe itself FAILED (git missing / spawn failure /
///   permission / not-a-directory / any other non-"not a repository" error), so
///   we CANNOT conclude it is not a repo. The caller must propagate this rather
///   than silently scratch a real repository.
pub fn probe_git_repo(dir: &Path) -> Result<bool> {
    // An absent root is a definite non-repo (scratch is correct); avoid a
    // confusing "cannot change to ...: No such file or directory" probe error.
    if !dir.exists() {
        return Ok(false);
    }
    let out = git_command(dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .wrap_err_with(|| format!("failed to spawn git to probe {}", dir.display()))?;
    if out.status.success() {
        // "true" = inside a work tree; "false" = inside a bare `.git` (not a
        // work tree) — either way a definite answer.
        return Ok(String::from_utf8_lossy(&out.stdout).trim() == "true");
    }
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if stderr.contains("not a git repository") {
        return Ok(false); // confirmed non-repo
    }
    // Any OTHER failure (permission denied, not-a-directory, corrupt repo, …)
    // is a probe error, NOT a confirmed non-repo: propagate.
    Err(eyre!(
        "git repository probe of {} failed: {}",
        dir.display(),
        stderr.trim()
    ))
}

/// Whether `refname` (e.g. `refs/heads/fleet/f/t`) resolves in `repo`.
pub fn git_ref_exists(repo: &Path, refname: &str) -> Result<bool> {
    let status = git_command(repo)
        .args(["show-ref", "--verify", "--quiet", refname])
        .status()
        .wrap_err("failed to run git show-ref")?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(eyre!("git show-ref exited with {status}")),
    }
}

/// A prepared `git worktree` checkout for one fleet task.
#[derive(Debug, Clone)]
pub struct PreparedWorktree {
    /// Canonical controller repository root.
    pub repo_root: PathBuf,
    /// The TASK-STABLE branch checked out (`fleet/<fleet>/<task>`). Kept as the
    /// deliverable on completion; the checkout is removed, the branch is not.
    pub branch: String,
    /// The worktree checkout directory — the worker's cwd.
    pub checkout: PathBuf,
    /// The repository's common git directory (`<repo>/.git` for a normal repo),
    /// canonical + absolute. Under `FsGrant::Host` the worker sandbox rw-binds
    /// exactly THIS path (`repo_git_write`), so `git commit` inside the checkout
    /// can reach it (objects/refs/logs live here, outside the checkout) — the
    /// pool threads this into the sandbox grant + worktree admin plumbing.
    pub git_dir: PathBuf,
    /// This checkout's PER-WORKTREE admin dir (`<git_dir>/worktrees/<slug>`),
    /// where its HEAD/index/logs live. Resolved from the linked worktree's
    /// `.git` pointer file.
    pub worktree_git_dir: PathBuf,
    /// The branch's head commit right after prepare.
    pub base_commit: String,
}

/// Create a worktree checkout of a fleet task's branch at `checkout`.
///
/// `work_root` is the pool's `fleet-work` root; the `checkout` MUST resolve
/// safely under it (no symlinked component, no escape — [`assert_checkout_contained`]),
/// which is what makes the removals here safe (HIGH #2: never create or
/// `remove_dir_all` outside `fleet-work`).
///
/// The BRANCH (`fleet/<fleet>/<task>`) is stable across attempts — it is what
/// carries a task's committed work from one attempt to the next. The checkout
/// DIRECTORY is not: every attempt gets a directory of its own
/// ([`new_work_checkout`]), so nothing still running in an earlier attempt's
/// directory can write into this one.
///
/// 1. Whatever sits at `checkout` (normally nothing) is freed first by
///    [`force_free_checkout`] — even a LOCKED worktree (HIGH #5) — WITHOUT
///    deleting the branch.
/// 2. If the branch exists, `git worktree add --force <checkout> <branch>` (NO
///    `-b`), so the checkout continues from the branch's last commit;
///    otherwise `git worktree add -b <branch> <checkout> HEAD` for a fresh task.
///    `--force` because the branch may still be checked out in the directory of
///    an interrupted attempt whose work has yet to be recovered: this checkout
///    is created EMPTY beside it and is only populated after the caller has
///    committed that work and retired that directory.
///
/// The branch is NEVER deleted here — it is the deliverable. Every git op runs
/// hooks-disabled (module SECURITY note).
fn resolve_controller_repo(repo_root: &Path) -> Result<(PathBuf, PathBuf)> {
    if !is_git_repo(repo_root) {
        return Err(eyre!(
            "controller workspace {} is not a git repository",
            repo_root.display()
        ));
    }
    let canonical_root = std::fs::canonicalize(repo_root)
        .wrap_err_with(|| format!("failed to canonicalize repo root {}", repo_root.display()))?;
    let git_dir = git_common_dir(&canonical_root)?;
    Ok((canonical_root, git_dir))
}

pub fn prepare_fleet_worktree(
    repo_root: &Path,
    work_root: &Path,
    branch: &str,
    checkout: &Path,
) -> Result<PreparedWorktree> {
    validate_fleet_branch(branch)?;
    let (canonical_root, git_dir) = resolve_controller_repo(repo_root)?;

    // HIGH #2: prove the checkout is safely contained in `fleet-work` with NO
    // symlinked component in its parent chain, BEFORE any create/remove. This
    // both refuses a swapped-in symlink at the checkout (which would redirect
    // the worker's writes) and guarantees no reconcile removal can escape
    // `fleet-work` into unrelated data or the controller repo.
    assert_checkout_contained(work_root, checkout)?;

    // Ensure the parent exists so `git worktree add` can create the leaf (the
    // parent chain is now proven symlink-free + contained).
    if let Some(parent) = checkout.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create worktree parent {}", parent.display()))?;
    }

    // Provision a commit identity so a headless worker's plain `git commit`
    // works (HIGH #4). Only set when the repo has NONE, so a user's configured
    // identity is never clobbered; the controller auto-commit passes `-c user.*`
    // regardless, so this is a convenience, not the deliverable guarantee.
    provision_commit_identity(&canonical_root);

    let branch_ref = format!("refs/heads/{branch}");
    let branch_exists = git_ref_exists(&canonical_root, &branch_ref)?;
    let checkout_exists = checkout.symlink_metadata().is_ok();

    // Reconcile a leftover checkout/branch from a prior (interrupted) attempt —
    // robust to a LOCKED leftover (HIGH #5).
    if checkout_exists || branch_exists {
        force_free_checkout(&canonical_root, Some(&git_dir), work_root, checkout);
    }

    // Re-add. Keep the branch (resume from its last commit) if it exists;
    // otherwise create it off HEAD.
    //
    // `--no-checkout` (defence-in-depth, module SECURITY note): the controller's
    // `worktree add` sets HEAD + the admin files but does NOT write the working
    // tree, so a worker-planted local `.git/config` `filter.*.smudge` +
    // `.git/info/attributes` cannot execute HOST-SIDE (as the daemon) during the
    // checkout. The worker POPULATES the working tree itself INSIDE its sandbox
    // (`git reset --hard`, at the worker's grant) — see the worktree worker's
    // populate step — so any smudge filter runs contained.
    let checkout_str = checkout.to_string_lossy();
    if branch_exists {
        run_git(
            &canonical_root,
            &[
                "worktree",
                "add",
                "--force",
                "--no-checkout",
                &checkout_str,
                branch,
            ],
        )
        .wrap_err("git worktree add (resume existing fleet branch) failed")?;
    } else {
        run_git(
            &canonical_root,
            &[
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                branch,
                &checkout_str,
                "HEAD",
            ],
        )
        .wrap_err("git worktree add (fresh fleet branch) failed")?;
    }

    // The branch head right after prepare — the base for the deliverable check.
    let base_commit = run_git(&canonical_root, &["rev-parse", branch]).unwrap_or_default();

    // This checkout's PER-WORKTREE admin dir (`<git_dir>/worktrees/<slug>`),
    // read from the linked worktree's `.git` pointer file (fall back to the
    // conventional slug = checkout basename).
    let worktree_git_dir = worktree_admin_dir(checkout).unwrap_or_else(|| {
        let slug = match checkout.file_name() {
            Some(name) => name,
            None => checkout.as_os_str(),
        };
        git_dir.join("worktrees").join(slug)
    });

    Ok(PreparedWorktree {
        repo_root: canonical_root,
        branch: branch.to_string(),
        checkout: checkout.to_path_buf(),
        git_dir,
        worktree_git_dir,
        base_commit,
    })
}

/// What the directory a durable record names as holding a task's work turned
/// out to be. See [`inspect_recorded_checkout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedCheckout {
    /// Nothing is there any more — no path, or an empty directory. There is
    /// nothing to recover from it and nothing to lose by removing it.
    Gone,
    /// It is still a worktree of this repository that git works in, so
    /// [`recovery_snapshot_command`] can commit whatever it holds to the task
    /// branch — whichever branch, or none, its `HEAD` was left on.
    Recoverable,
    /// Something is there and git cannot commit from it; the string says why.
    /// It may be the only copy of the task's work, so it must be left exactly
    /// as it is: not swept, not reset, not replaced.
    Unrecoverable(String),
}

/// Look at `checkout`, the directory a durable record names as holding an
/// interrupted attempt's work, and say what can be done with it.
///
/// A caller that recovers work asks here before it does anything to the
/// task's directories. The answer is about committing FROM the directory,
/// never about working in it (a process of the dead attempt may still be
/// writing there).
///
/// [`RecordedCheckout::Recoverable`] needs ALL of these:
///
/// - `checkout` is an existing directory proven contained in `work_root` with
///   no symlinked component (the same [`assert_checkout_contained`] proof
///   `prepare_fleet_worktree` requires — a failure is an `Err`, not a fallback);
/// - git has it REGISTERED as a worktree of `repo_root`, not marked prunable;
/// - its `.git` pointer resolves to an admin dir under this repository's own
///   `<git_dir>/worktrees`.
///
/// Where its `HEAD` points is NOT one of them. An attempt that detached its
/// `HEAD` or switched to another branch before it died still left its work in
/// the directory, and the snapshot commits the directory's content to the task
/// branch whatever `HEAD` says.
///
/// This MUTATES NOTHING: no `worktree add`, no checkout, no index write. The
/// only git invocations are read-only and go through [`git_command`] (hooks
/// disabled, global/system config masked), so the controller-side code-exec
/// fence of the module SECURITY note holds unchanged.
///
/// It cannot tell a populated working tree from one the worker never populated
/// (`--no-checkout` leaves it empty of files, but with its `.git` pointer). The
/// caller must know that from its own durable record before trusting the
/// tree's contents.
pub fn inspect_recorded_checkout(
    repo_root: &Path,
    work_root: &Path,
    checkout: &Path,
) -> Result<RecordedCheckout> {
    // Only the cheap repo check runs before the `Gone` checks: a missing or
    // empty checkout must report `Ok(Gone)` without canonicalizing the root or
    // running `git rev-parse --git-common-dir`, so a git failure there cannot
    // turn `Gone` into an `Err`.
    if !is_git_repo(repo_root) {
        return Err(eyre!(
            "controller workspace {} is not a git repository",
            repo_root.display()
        ));
    }
    if checkout.symlink_metadata().is_err() {
        return Ok(RecordedCheckout::Gone);
    }
    assert_checkout_contained(work_root, checkout)?;
    let unrecoverable = |why: &str| Ok(RecordedCheckout::Unrecoverable(why.to_string()));
    if !checkout.is_dir() {
        return unrecoverable("it is not a directory");
    }
    let empty = std::fs::read_dir(checkout)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false);
    if empty {
        return Ok(RecordedCheckout::Gone);
    }

    let canonical_root = std::fs::canonicalize(repo_root)
        .wrap_err_with(|| format!("failed to canonicalize repo root {}", repo_root.display()))?;
    let git_dir = git_common_dir(&canonical_root)?;
    let Ok(canonical_checkout) = std::fs::canonicalize(checkout) else {
        return unrecoverable("its path cannot be resolved");
    };

    let listing = run_git(&canonical_root, &["worktree", "list", "--porcelain"])
        .wrap_err("git worktree list failed")?;
    let entry = listing.split("\n\n").find(|block| {
        block.lines().any(|line| {
            line.strip_prefix("worktree ").is_some_and(|path| {
                std::fs::canonicalize(path).is_ok_and(|path| path == canonical_checkout)
            })
        })
    });
    let Some(entry) = entry else {
        return unrecoverable("git no longer lists it as a worktree of the repository");
    };
    if entry
        .lines()
        .any(|line| line == "prunable" || line.starts_with("prunable "))
    {
        return unrecoverable("git lists it as a worktree whose `.git` file is missing or broken");
    }

    // The pointer file must lead back into THIS repository's worktree admin
    // area, so a commit made in the directory lands in this repository.
    let admin = worktree_admin_dir(checkout).and_then(|dir| std::fs::canonicalize(dir).ok());
    if !admin.is_some_and(|admin| admin.starts_with(git_dir.join("worktrees"))) {
        return unrecoverable("its `.git` file does not lead back to the repository");
    }
    Ok(RecordedCheckout::Recoverable)
}

/// Create `checkout` as a NEW, EMPTY directory: the place a commit's checks
/// run, where nothing an earlier run left behind (a build cache, a file git
/// ignores, a half-written edit) can be seen. The worker fills it inside its
/// own sandbox with [`clean_checkout_command`].
///
/// `checkout` must be proven contained in `work_root`, like every directory
/// this module creates or removes. Whatever already sits there is removed
/// first; a directory that cannot be emptied is an `Err`. No git runs here and
/// the directory is not registered with any repository. Remove it with
/// [`remove_checkout_keep_branch`].
pub fn prepare_clean_checkout_dir(work_root: &Path, checkout: &Path) -> Result<()> {
    assert_checkout_contained(work_root, checkout)?;
    if let Some(parent) = checkout.parent() {
        std::fs::create_dir_all(parent)
            .wrap_err_with(|| format!("failed to create checkout parent {}", parent.display()))?;
    }
    remove_contained_dir(work_root, checkout);
    std::fs::create_dir(checkout)
        .wrap_err_with(|| format!("failed to create clean checkout {}", checkout.display()))
}

/// The POSIX `sh -c` command that turns the empty directory it runs in into a
/// checkout of exactly `commit`, whose files do not depend on anything a
/// worker can write into the task repository's `.git` directory.
///
/// The directory becomes a repository OF ITS OWN. `git init` gives it a new
/// `.git` with default configuration, and it borrows the task repository's
/// object store (`git_dir`, that repository's common `.git` directory) through
/// `objects/info/alternates` — nothing else. The task repository's
/// `.git/config`, `.git/info/attributes` and hooks are not read there, so a
/// `filter.*` driver, an attribute line or a hook planted in them cannot run
/// and cannot change one byte of the checked-out files. What the files hold is
/// decided by the commit alone: its blobs, and the conversions its own
/// committed `.gitattributes` ask for (line endings, `ident`,
/// `working-tree-encoding`). A filter the commit names has no driver here and
/// leaves the blob as it is.
///
/// `HEAD` is detached at `commit`, so nothing run there moves a ref by
/// committing; the task repository's branches are not visible at all.
///
/// `commit` must be a full object id, never a ref name: the caller checks out
/// the immutable object it read, not whatever a name resolves to now. `Err`
/// for anything else, and for a `git_dir` that cannot be written to an
/// alternates file (not absolute, not UTF-8, or holding a line break).
///
/// PLATFORM: POSIX `sh`, like [`deliverable_commit_command`]. The worker's
/// command builder masks the global and system configuration in the
/// environment.
pub fn clean_checkout_command(git_dir: &Path, commit: &str) -> Result<String> {
    validate_object_id(commit)?;
    let objects = git_dir.join("objects");
    let objects = objects
        .to_str()
        .filter(|path| git_dir.is_absolute() && !path.contains(['\n', '\r']))
        .ok_or_else(|| {
            eyre!(
                "the object store of {} cannot be named in an alternates file",
                git_dir.display()
            )
        })?;
    // A repository's object format is fixed when it is created, and it must
    // be the one the borrowed objects are stored in.
    let object_format = if commit.len() == 64 {
        " --object-format=sha256"
    } else {
        ""
    };
    Ok(format!(
        "git -c init.defaultBranch=detached init -q --template={object_format} . \
         && printf '%s\\n' {objects} > .git/objects/info/alternates \
         && git -c core.hooksPath=/dev/null -c advice.detachedHead=false \
         checkout -q --detach {commit}",
        objects = sh_single_quote(objects),
    ))
}

/// Whether `commit`'s tree holds a REGULAR FILE at the repository-relative
/// `path`. A directory, a symlink, a submodule or nothing at all is `false`.
///
/// This is how "the deliverable contains this file" is decided: against the
/// immutable commit, not against a working directory that also holds whatever
/// git ignores. Read-only, through [`git_command`], with the path taken
/// literally (no glob, no pathspec magic).
///
/// `Err` for a `commit` that is not a full object id, a `path` that is not a
/// plain relative path, or a git failure — never a silent `false`.
pub fn commit_has_regular_file(repo_root: &Path, commit: &str, path: &str) -> Result<bool> {
    validate_object_id(commit)?;
    let mut parts = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(eyre!("`{path}` is not a plain repository-relative path")),
        }
    }
    let wanted = parts.join("/");
    if wanted.is_empty() || wanted.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(eyre!("`{path}` is not a plain repository-relative path"));
    }
    let output = git_command(repo_root)
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["ls-tree", "-z", "--full-tree", commit, "--", &wanted])
        .output()
        .wrap_err("failed to run git ls-tree")?;
    if !output.status.success() {
        return Err(eyre!(
            "git ls-tree {commit} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    // Each entry is `<mode> <type> <object>\t<path>`, NUL-terminated.
    let listing = String::from_utf8_lossy(&output.stdout);
    Ok(listing.split('\0').any(|entry| {
        entry.split_once('\t').is_some_and(|(meta, listed)| {
            listed == wanted && meta.starts_with("100") && meta.split(' ').nth(1) == Some("blob")
        })
    }))
}

/// `<stem>.<suffix>`: a directory that belongs to the task whose stem is
/// `stem` (`<work_root>/<fleet>/<task>`).
fn task_dir(stem: &Path, suffix: &str) -> Result<PathBuf> {
    let mut name = stem
        .file_name()
        .ok_or_else(|| eyre!("task directory {} has no name", stem.display()))?
        .to_os_string();
    name.push(".");
    name.push(suffix);
    Ok(stem.with_file_name(name))
}

/// A directory for a task's work checkout that no attempt has used before:
/// `<stem>.work-<random>`.
///
/// Every attempt works in a directory of its own. A process an interrupted
/// attempt left running knows only that attempt's directory (and its sandbox
/// confines it there), so it cannot write where the next attempt works.
pub fn new_work_checkout(stem: &Path) -> Result<PathBuf> {
    task_dir(stem, &format!("work-{}", uuid::Uuid::new_v4().simple()))
}

/// Whether `checkout` is a work checkout of the task whose stem is `stem` — a
/// sibling named `<stem>.work-…`. A path read back from a record is checked
/// with this before anything is done to it.
pub fn is_work_checkout(stem: &Path, checkout: &Path) -> bool {
    let (Some(stem_name), Some(name)) = (stem.file_name(), checkout.file_name()) else {
        return false;
    };
    checkout.parent() == stem.parent()
        && name
            .to_string_lossy()
            .strip_prefix(&*stem_name.to_string_lossy())
            .is_some_and(|rest| rest.starts_with(".work-") && rest.len() > ".work-".len())
}

/// The directory of a clean checkout for one verification of the task whose
/// stem is `stem`: `<stem>.verify-<label>`. See [`prepare_clean_checkout_dir`].
pub fn clean_checkout_path(stem: &Path, label: &str) -> Result<PathBuf> {
    task_dir(stem, &format!("verify-{label}"))
}

/// Remove every checkout directory that belongs to ONE task, except `keep`.
///
/// A task's directories all sit next to each other and are named after its
/// `stem` (`<work_root>/<fleet>/<task>`) plus a dot-suffix:
/// `<stem>.<anything>` ([`new_work_checkout`], [`clean_checkout_path`]). The
/// stem's own name never contains a dot (it comes from
/// [`octos_core::safe_filename`]), so the dot-suffix can only match THIS task's
/// directories — never another task whose id merely starts the same way, and
/// never the bare `<stem>` directory itself.
///
/// Each one is freed with [`remove_checkout_keep_branch`] (contained removal,
/// its own admin entry cleared, no branch deleted). Best-effort.
pub fn sweep_task_checkouts(repo_root: &Path, work_root: &Path, stem: &Path, keep: Option<&Path>) {
    let (Some(parent), Some(name)) = (stem.parent(), stem.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        remove_checkout_keep_branch(repo_root, work_root, &path);
    }
}

/// A full git object id: 40 (SHA-1) or 64 (SHA-256) lower-case hex digits.
/// Anything else — a ref name, an abbreviation, an option — is refused, so a
/// value read from a record can never be parsed by git as something else.
fn validate_object_id(id: &str) -> Result<()> {
    let hex = id
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if hex && (id.len() == 40 || id.len() == 64) {
        Ok(())
    } else {
        Err(eyre!("`{id}` is not a full git object id"))
    }
}

/// The commit `branch` points at and the git tree id OF THAT COMMIT, read
/// host-side. The tree id is the digest a test receipt is bound to: it names the
/// exact content that was verified, independent of the mutable branch name.
///
/// The tree is resolved from the commit id just read — an immutable object —
/// never from the ref a second time, so a writer that moves the branch between
/// the two reads cannot pair one commit with another commit's tree.
///
/// Read-only (`rev-parse`) through [`git_command`], so it is safe to run
/// host-side on a branch a worker controls. A missing branch is an `Err`: the
/// caller must never treat "could not read" as an empty or matching digest.
pub fn branch_commit_and_tree(repo_root: &Path, branch: &str) -> Result<(String, String)> {
    validate_fleet_branch(branch)?;
    let commit = run_git(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .wrap_err_with(|| format!("reading the head commit of {branch} failed"))?;
    let tree = run_git(
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{commit}^{{tree}}"),
        ],
    )
    .wrap_err_with(|| format!("reading the tree of commit {commit} failed"))?;
    if commit.is_empty() || tree.is_empty() {
        return Err(eyre!(
            "git returned an empty commit or tree id for branch {branch}"
        ));
    }
    Ok((commit, tree))
}

/// The POSIX `sh -c` command an attempt runs — in a sandbox confined to the
/// interrupted attempt's checkout — to commit whatever that attempt left there,
/// so the leftover work becomes an immutable commit that can be digested and
/// verified.
///
/// It is [`deliverable_commit_command`] preceded by the removal of a stale
/// `index.lock`: a host killed during a git index write leaves that lock behind,
/// and every later `git add` in the checkout would refuse to run. Removing it is
/// sound only because reclamation happens after the prior attempt's lease was
/// reclaimed; it does NOT stop a writer that outlived its host. The caller
/// deals with that one by not staying: it retires the checkout once this
/// command has committed, and continues in another directory.
///
/// The caller gates on this command's exit code: a snapshot that did not commit
/// leaves the tree unknown, and an unknown tree cannot be verified. A directory
/// that holds exactly the branch's tree is still a no-op (exit 0).
///
/// `Err` for a `branch` that is not a valid fleet branch name.
///
/// PLATFORM: POSIX `sh`, like [`deliverable_commit_command`].
pub fn recovery_snapshot_command(branch: &str, message: &str) -> Result<String> {
    Ok(format!(
        "rm -f \"$(git rev-parse --git-dir)/index.lock\" && {}",
        deliverable_commit_command(branch, message)?
    ))
}

/// Parse a linked worktree's `<checkout>/.git` pointer file
/// (`gitdir: <git_dir>/worktrees/<slug>`) to locate its per-worktree admin dir.
fn worktree_admin_dir(checkout: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(checkout.join(".git")).ok()?;
    let target = content.trim().strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(target);
    Some(if path.is_absolute() {
        path
    } else {
        checkout.join(path)
    })
}

/// The POSIX `sh -c` command a fleet worktree worker's auto-commit runs INSIDE
/// its OWN sandbox (dissolution (b), module SECURITY note) to land what the
/// checkout it runs in HOLDS on the task branch `branch`: `git add -A`, then —
/// only if that content is not already the branch's tree — one new commit of
/// it whose parent is the branch's head, and the branch moved to that commit.
/// A directory that holds exactly the branch's tree is a no-op (exit 0), so it
/// is safe to run even when the worker already committed.
///
/// The commit is built from the directory's content and the BRANCH, not from
/// the checkout's `HEAD` (`write-tree`, `commit-tree`, `update-ref`). A worker
/// that detached its `HEAD` or switched to another branch still delivers what
/// its directory holds, on the task branch, and nothing is committed to
/// whatever `HEAD` names. With `HEAD` on the task branch — the ordinary case —
/// the result is the commit `git commit` would have made. The branch moves
/// only if it still points where this command read it; a branch something else
/// moved in between fails the command (non-zero exit) rather than being
/// overwritten.
///
/// It runs at the WORKER's grant (network `None` → no egress), so a
/// worker-planted local-config `filter.*.clean` triggered by `git add` is
/// CONTAINED — never executed host-side with the controller's network. Hooks
/// are disabled (`-c core.hooksPath=/dev/null`, belt), and `commit-tree` runs
/// none. The repository's LOCAL config is left in force: running the worker's
/// OWN local-config `filter.*` at its contained grant is exactly the point
/// (dissolution (b)). The string itself does not mask the global/system config
/// either; the fleet worker's command builder does that in the environment, as
/// the shell tool does for the agent's own `git` commands. Whether a
/// deliverable landed is decided by the caller from the branch's commit and
/// tree, read host-side ([`branch_commit_and_tree`]).
///
/// `Err` for a `branch` that is not a valid fleet branch name.
///
/// PLATFORM: the returned string is POSIX `sh` (`&&`, `$(…)`, `if …; then …;
/// fi`, single-quote escaping) and is only valid where the worker sandbox runs
/// a POSIX shell. `cmd /C` — the Windows shell fallback — cannot execute it, so
/// fleet worktree WORKERS are Unix-only. The controller-side helpers in this
/// module (which spawn git directly, no shell) are cross-platform, and their
/// tests run everywhere; the tests that exercise THIS contract by shelling out
/// to `sh` are `#[cfg(unix)]`.
pub fn deliverable_commit_command(branch: &str, message: &str) -> Result<String> {
    validate_fleet_branch(branch)?;
    let msg = sh_single_quote(message);
    let branch_ref = sh_single_quote(&format!("refs/heads/{branch}"));
    // `-c core.hooksPath=/dev/null` on the ops that could run a hook (belt):
    // even a planted `post-index-change` or `reference-transaction` hook never
    // runs. This is defense in depth; the commit already runs INSIDE the
    // worker's sandbox at its (contained) grant. The LOCAL config is
    // deliberately left in force: the worker's OWN local-config `filter.*`
    // running at its contained grant is the point (dissolution (b)).
    Ok(format!(
        "git -c core.hooksPath=/dev/null add -A \
         && tree=$(git write-tree) \
         && tip=$(git rev-parse --verify --quiet {branch_ref}) \
         && if [ \"$tree\" != \"$(git rev-parse --verify --quiet \"${{tip}}^{{tree}}\")\" ]; then \
         commit=$(git -c user.name='octos fleet worker' -c user.email='fleet-worker@octos.local' \
         -c commit.gpgsign=false commit-tree \"$tree\" -p \"$tip\" -m {msg}) \
         && git -c core.hooksPath=/dev/null update-ref {branch_ref} \"$commit\" \"$tip\"; fi"
    ))
}

/// The POSIX `sh -c` command that POPULATES a fleet worktree's working tree
/// INSIDE the worker's own sandbox. [`prepare_fleet_worktree`] creates the
/// checkout with `--no-checkout` (so a planted local smudge filter can't run
/// host-side as the daemon — module SECURITY note), which leaves the working
/// tree EMPTY; the worker must therefore restore it from the branch head before
/// working. `git reset --hard` writes the working tree + index to HEAD (the
/// task branch), running any smudge filter at the WORKER's grant — contained.
/// Runs hooks-disabled (`-c core.hooksPath=/dev/null`); a fresh branch restores
/// the base tree, a resumed branch restores the prior attempt's committed work.
pub fn worktree_populate_command() -> String {
    "git -c core.hooksPath=/dev/null reset -q --hard".to_string()
}

/// Single-quote `s` for safe interpolation into a POSIX `sh -c` command (wrap in
/// `'…'`, render each embedded `'` as `'\''`). Used only for the deliverable
/// commit MESSAGE, which runs inside the WORKER's own sandbox — this is
/// correctness (a message with a quote must not break the command), not a trust
/// boundary.
pub fn sh_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Best-effort removal of a fleet task's worktree CHECKOUT, KEEPING the branch.
///
/// Used on two paths: (a) after a task is ACCEPTED (free the disk, keep the
/// `fleet/*` branch as the deliverable) and (b) to roll back a checkout a
/// dispatch created but never ran an attempt in. An interrupted or unaccepted
/// attempt's checkout is NOT removed — it may hold uncommitted work. Robust to
/// a LOCKED checkout (HIGH #5) and NEVER removes a
/// directory not proven contained in `fleet-work` (HIGH #2). Deliberately does
/// NOT run `git branch -D` — the branch is the deliverable the keeper/user
/// reviews and merges. Every git op runs hooks-disabled (module SECURITY note).
pub fn remove_checkout_keep_branch(repo_root: &Path, work_root: &Path, checkout: &Path) {
    // Compute the git common dir best-effort so a stale (possibly locked) admin
    // entry can be cleared. If it fails, everything else still runs — only the
    // admin-entry clearing is skipped (there is no safe repo-global substitute;
    // see `force_free_checkout`).
    let git_dir = git_common_dir(repo_root).ok();
    force_free_checkout(repo_root, git_dir.as_deref(), work_root, checkout);
}

/// Free a (possibly LOCKED) worktree checkout, KEEPING the branch (HIGH #5):
/// `unlock` (locked worktrees refuse a single `--force`), then
/// `remove --force --force`, then a CONTAINED (#2) dir cleanup for a leftover,
/// then clear any stale admin entry left behind (a locked entry survives, and
/// would keep the branch recorded as checked-out, wedging every relaunch).
/// All git ops run hooks-disabled.
///
/// Every step is scoped to THIS `checkout`. There is deliberately no
/// `git worktree prune`: prune is repo-GLOBAL and deletes the admin entry of
/// every worktree whose checkout is momentarily missing, and `git worktree add`
/// registers its entry BEFORE the checkout exists — so a prune here silently
/// unregistered any worktree being created concurrently, leaving its branch
/// checked out nowhere. That reaches across FEATURES (fleet checkouts and peer
/// fences share one repo), and `clear_stale_admin_entry` already covers this
/// checkout's own stale entry, which is all prune was wanted for.
///
/// `git_dir` is `None` only when the common dir could not be resolved; the
/// admin-entry clearing is then skipped rather than widened to a global prune.
fn force_free_checkout(repo: &Path, git_dir: Option<&Path>, work_root: &Path, checkout: &Path) {
    let checkout_str = checkout.to_string_lossy();
    // A locked worktree needs an explicit unlock (or `--force` TWICE). Both are
    // best-effort — errors ("not locked", "not a working tree") are expected.
    let _ = run_git(repo, &["worktree", "unlock", &checkout_str]);
    let _ = run_git(
        repo,
        &["worktree", "remove", "--force", "--force", &checkout_str],
    );
    // Clear a leftover checkout dir ONLY if provably contained in fleet-work.
    remove_contained_dir(work_root, checkout);
    // Clear a stale (possibly locked) admin entry still pointing at this
    // checkout, so git stops treating the directory as a worktree of the
    // task's branch.
    if let Some(git_dir) = git_dir {
        clear_stale_admin_entry(git_dir, checkout);
    }
}

/// Clear the worktree admin entry for `checkout` and NOTHING else.
///
/// The safe replacement for a repo-global `git worktree prune` on any cleanup
/// path: prune also unregisters worktrees that merely have no checkout on disk
/// yet, which is the normal state mid-`git worktree add`. See
/// [`force_free_checkout`]. Best-effort — a repo whose common dir cannot be
/// resolved is left untouched.
pub fn clear_worktree_admin_entry(repo_root: &Path, checkout: &Path) {
    if let Ok(git_dir) = git_common_dir(repo_root) {
        clear_stale_admin_entry(&git_dir, checkout);
    }
}

/// `remove_dir_all(checkout)` ONLY when it is proven contained in `fleet-work`
/// with no symlinked component (HIGH #2). A path we cannot prove contained is
/// left untouched and logged — we NEVER remove outside `fleet-work`.
fn remove_contained_dir(work_root: &Path, checkout: &Path) {
    if !checkout.exists() {
        return;
    }
    match assert_checkout_contained(work_root, checkout) {
        Ok(()) => {
            if let Err(error) = std::fs::remove_dir_all(checkout) {
                tracing::warn!(
                    checkout = %checkout.display(), %error,
                    "fleet worktree: failed to remove leftover checkout directory",
                );
            }
        }
        Err(error) => tracing::warn!(
            checkout = %checkout.display(), %error,
            "fleet worktree: refusing to remove a checkout not proven contained in fleet-work",
        ),
    }
}

/// Remove a stale worktree admin entry (`<git_dir>/worktrees/<slug>`) still
/// referencing `checkout` — the leftover a LOCKED worktree's `prune` skips,
/// which keeps the branch recorded as checked-out and wedges relaunch (HIGH #5).
/// Contained-path checked: only an entry physically under `<git_dir>/worktrees`
/// is removed, and only when its recorded `gitdir` resolves to `checkout`.
fn clear_stale_admin_entry(git_dir: &Path, checkout: &Path) {
    let worktrees_dir = git_dir.join("worktrees");
    let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
        return;
    };
    let want = canonical_leaf(checkout);
    for entry in entries.flatten() {
        let admin = entry.path();
        // Containment: never touch anything outside `<git_dir>/worktrees`.
        if !admin.starts_with(&worktrees_dir) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        // `gitdir` records "<checkout>/.git"; its parent is the checkout.
        let recorded = PathBuf::from(content.trim());
        let recorded_checkout = recorded.parent().map(Path::to_path_buf).unwrap_or(recorded);
        if canonical_leaf(&recorded_checkout) == want && want.is_some() {
            if let Err(error) = std::fs::remove_dir_all(&admin) {
                tracing::warn!(
                    admin = %admin.display(), %error,
                    "fleet worktree: failed to clear stale worktree admin entry",
                );
            }
        }
    }
}

/// Resolve a path's canonical LOCATION even when its leaf does not exist:
/// canonicalize the parent (resolving any symlink) and re-attach the leaf. Used
/// to match a removed checkout against a recorded (canonical) `gitdir`.
fn canonical_leaf(p: &Path) -> Option<PathBuf> {
    let parent = p.parent()?;
    let name = p.file_name()?;
    Some(std::fs::canonicalize(parent).ok()?.join(name))
}

/// Prove `checkout` is safely contained in `work_root` (HIGH #2), rejecting any
/// symlinked component in its parent chain and any escape. `work_root` (the
/// pool's `fleet-work` root) is created + canonicalized as the trust anchor;
/// `checkout` must be LEXICALLY under it with only `Normal` components (the pool
/// derives it from `safe_filename`, so this is defence in depth), and every
/// EXISTING component from the root down must not be a symlink.
///
/// Point-in-time only (TOCTOU): a component could be swapped for a symlink
/// between this check and the subsequent git/`remove_dir_all`. That is sound
/// under v1's single-writer-per-task assumption (the pool also serialises
/// dispatch per task), a point-in-time containment, not a race-proof guarantee
/// against a hostile concurrent mutator of the task's own work root.
fn assert_checkout_contained(work_root: &Path, checkout: &Path) -> Result<()> {
    std::fs::create_dir_all(work_root)
        .wrap_err_with(|| format!("failed to create fleet-work root {}", work_root.display()))?;
    let canonical_root = std::fs::canonicalize(work_root).wrap_err_with(|| {
        format!(
            "failed to canonicalize fleet-work root {}",
            work_root.display()
        )
    })?;
    let rel = checkout.strip_prefix(work_root).map_err(|_| {
        eyre!(
            "worktree checkout {} is not under the fleet-work root {}",
            checkout.display(),
            work_root.display()
        )
    })?;
    let mut resolved = canonical_root.clone();
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => {
                resolved.push(name);
                if let Ok(meta) = resolved.symlink_metadata() {
                    if meta.file_type().is_symlink() {
                        return Err(eyre!(
                            "worktree checkout component {} is a symlink; refusing to create or \
                             remove a worktree through it",
                            resolved.display()
                        ));
                    }
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(eyre!(
                    "worktree checkout {} has an unsafe path component ({comp:?})",
                    checkout.display()
                ));
            }
        }
    }
    if !resolved.starts_with(&canonical_root) {
        return Err(eyre!(
            "worktree checkout {} resolves outside the fleet-work root {}",
            resolved.display(),
            canonical_root.display()
        ));
    }
    Ok(())
}

/// Set a local commit identity when the repo has NONE (HIGH #4). Never clobbers
/// an existing (global or local) identity; hooks-disabled like every op here.
fn provision_commit_identity(repo: &Path) {
    let has_email = run_git(repo, &["config", "user.email"])
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_email {
        let _ = run_git(repo, &["config", "user.email", "fleet-worker@octos.local"]);
        let _ = run_git(repo, &["config", "user.name", "octos fleet worker"]);
    }
}

/// The repository's common git directory (`<repo>/.git` for a normal repo),
/// absolute. This is what must be WRITABLE in the worker sandbox for a commit
/// inside a worktree checkout to succeed (objects/refs/logs and the new
/// worktree's admin files all live under it).
fn git_common_dir(repo_root: &Path) -> Result<PathBuf> {
    let raw = run_git(repo_root, &["rev-parse", "--git-common-dir"])?;
    let p = PathBuf::from(raw);
    let abs = if p.is_absolute() {
        p
    } else {
        repo_root.join(p)
    };
    Ok(std::fs::canonicalize(&abs).unwrap_or(abs))
}

/// Run a controller-side `git <args>` in `repo` through [`git_command`] (hooks
/// disabled + global/system config masked), returning trimmed stdout on success
/// or an error carrying stderr on failure. Routing EVERY op through
/// [`git_command`] is what closes the hook/filter code-exec surface across all
/// config sources (module SECURITY note).
fn run_git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = git_command(repo)
        .args(args)
        .output()
        .wrap_err_with(|| format!("failed to run git {}", args.join(" ")))?;
    if !output.status.success() {
        return Err(eyre!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Defensive validation of a fleet branch name. The pool derives it from
/// [`octos_core::safe_filename`] (only `[A-Za-z0-9_-]` and `%XX`), so this is a
/// belt-and-suspenders guard against argument injection or a traversal segment.
fn validate_fleet_branch(branch: &str) -> Result<()> {
    if branch.is_empty() || branch.len() > 200 {
        return Err(eyre!("fleet branch name has an invalid length"));
    }
    if branch.starts_with('-') {
        return Err(eyre!(
            "fleet branch name must not start with '-' (git argument injection)"
        ));
    }
    if branch
        .bytes()
        .any(|b| b < 0x20 || b == 0x7F || b == b' ' || b == b'\\' || b == b':')
    {
        return Err(eyre!(
            "fleet branch name contains control, space, or unsafe characters"
        ));
    }
    for segment in branch.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(eyre!("fleet branch name has an unsafe path segment"));
        }
    }
    Ok(())
}

//! Canonical config/auth/data path resolver — the single source of truth.
//!
//! Every site that needs to know *where* octos reads/writes user config, auth
//! credentials, or runtime state MUST resolve through [`resolve_config_context`]
//! and consume the returned [`ConfigContext`]. No call site recomputes these
//! paths from the environment on its own — that split-brain divergence was the
//! root cause of the two prior failed attempts at XDG-primary config.
//!
//! # Resolution rules (codex-vetted)
//!
//! Inputs: the `--data-dir` CLI flag plus the `OCTOS_HOME` and
//! `OCTOS_CONFIG_DIR` environment variables. Empty-string env vars are treated
//! as unset. `OCTOS_HOME` is normalized (tilde-expanded, made absolute,
//! `canonicalize`d best-effort) before being compared to the default `~/.octos`.
//!
//! * `data_dir` = `--data-dir` > `$OCTOS_HOME` > `~/.octos`
//!   (state/sessions/skills — unchanged semantics).
//! * `is_explicit` = `--data-dir` set OR `OCTOS_CONFIG_DIR` set OR
//!   (`OCTOS_HOME` set AND its normalized form != `~/.octos`).
//!   `is_default = !is_explicit`.
//! * `config_home` = `OCTOS_CONFIG_DIR` if set, else `data_dir` when explicit,
//!   else the XDG default (`${XDG_CONFIG_HOME:-~/.config}/octos` on macOS+Linux,
//!   `%APPDATA%\octos` on Windows — see `xdg_config_home`).
//! * `auth_home` = `OCTOS_CONFIG_DIR` if set, else the same XDG default.
//!   **DECOUPLED from `data_dir`** so per-profile
//!   gateways (which run with `--data-dir <profile-data>`) keep the host's
//!   shared, global `octos auth login`.

use std::path::{Path, PathBuf};

/// Resolved, canonical paths for config / auth / runtime state.
///
/// Constructed exactly once per command entrypoint via
/// [`resolve_config_context`] and threaded to every consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigContext {
    /// Where `config.json` is read from / written to (when not project-local).
    pub config_home: PathBuf,
    /// Where `auth.json` lives. GLOBAL (XDG) unless `OCTOS_CONFIG_DIR` is set.
    pub auth_home: PathBuf,
    /// Runtime state root: episodes, sessions, skills, memory, logs.
    pub data_dir: PathBuf,
    /// `true` when no explicit override was supplied (default install). When
    /// `true`, config load may fall back to the legacy `~/.octos/config.json`
    /// and config migration into XDG is permitted.
    pub is_default: bool,
}

/// Read an environment variable, treating empty strings as unset.
fn env_nonempty(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => None,
    }
}

/// Best-effort path normalization for comparison: expand a leading `~`, make
/// the path absolute relative to `$HOME`/CWD, then `canonicalize` if the path
/// exists on disk. Falls back to the lexical form when canonicalization fails
/// (e.g. the directory does not exist yet).
fn normalize_for_compare(path: &Path) -> PathBuf {
    let absolute = normalize_for_return(path);
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

/// Normalize a path for RETURN (config_home / auth_home / data_dir): expand a
/// leading `~` and make it absolute, but do NOT `canonicalize`. Canonicalize is
/// reserved for the `is_default` *comparison* — applying it to returned paths
/// would resolve symlinks (e.g. macOS `/var`→`/private/var`), require the path
/// to already exist, and surprise callers/tests with a rewritten prefix. We
/// only need to guarantee no literal `~`/relative segment leaks into a file
/// path.
fn normalize_for_return(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    // Expand a leading `~` or `~/` against `$HOME`.
    let expanded = if s == "~" {
        dirs::home_dir().unwrap_or_else(|| path.to_path_buf())
    } else if let Some(rest) = s.strip_prefix("~/") {
        dirs::home_dir().map_or_else(|| path.to_path_buf(), |h| h.join(rest))
    } else {
        path.to_path_buf()
    };
    if expanded.is_absolute() {
        expanded
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(expanded),
            Err(_) => expanded,
        }
    }
}

/// The legacy `~/.octos` root — the one definition of where legacy state
/// lives, shared by `run_migrations` here and the loader's back-compat
/// fallback in octos-cli. On Unix `dirs::home_dir()` consults `$HOME` (falling
/// back to the passwd entry); on Windows it resolves the `{FOLDERID_Profile}`
/// known folder and reads no environment variables, so load and migrate can
/// never disagree about the legacy root (#2722).
pub fn legacy_data_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".octos"))
}

/// The default runtime data dir: `~/.octos`.
///
/// Only a no-home fallback wrapper around [`legacy_data_dir`]; resolve the
/// legacy root itself through that helper, not here.
fn default_data_dir() -> PathBuf {
    legacy_data_dir().unwrap_or_else(|| PathBuf::from(".octos"))
}

/// The default config home for octos:
/// * Unix (macOS **and** Linux): `${XDG_CONFIG_HOME:-~/.config}/octos`. We use
///   true XDG `~/.config` on macOS too — NOT Apple's `~/Library/Application
///   Support` — because octos is a CLI and that's the prevailing CLI convention
///   (gh, nvim, helix, …); it's discoverable and matches Linux for one mental
///   model.
/// * Windows: `%APPDATA%\octos` (via `dirs::config_dir()`), the correct per-user
///   config home there (no `~/.config` convention on Windows).
///
/// Falls back to `~/.octos` only if the home/config dir can't be determined.
fn xdg_config_home() -> PathBuf {
    #[cfg(windows)]
    {
        dirs::config_dir()
            .map(|d| d.join("octos"))
            .unwrap_or_else(default_data_dir)
    }
    #[cfg(not(windows))]
    {
        // $XDG_CONFIG_HOME wins when set to an ABSOLUTE path (the spec ignores
        // relative values); else ~/.config.
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p.join("octos");
            }
        }
        dirs::home_dir()
            .map(|h| h.join(".config").join("octos"))
            .unwrap_or_else(default_data_dir)
    }
}

/// Resolve the canonical [`ConfigContext`] from the `--data-dir` flag plus the
/// `OCTOS_HOME` / `OCTOS_CONFIG_DIR` environment variables.
///
/// See the module docs for the full rule set. This is the ONLY function that
/// reads those env vars for path resolution.
pub fn resolve_config_context(cli_data_dir: Option<&Path>) -> ConfigContext {
    let octos_home = env_nonempty("OCTOS_HOME").map(PathBuf::from);
    let octos_config_dir = env_nonempty("OCTOS_CONFIG_DIR").map(PathBuf::from);

    // data_dir: --data-dir > $OCTOS_HOME > ~/.octos
    let data_dir = cli_data_dir
        .map(PathBuf::from)
        .or_else(|| octos_home.clone())
        .unwrap_or_else(default_data_dir);

    // Is OCTOS_HOME a non-default override? Compare normalized paths so
    // `OCTOS_HOME=~/.octos`, `OCTOS_HOME=$HOME/.octos`, and a trailing-slash
    // variant all resolve to the default (no split-brain).
    let is_explicit = cli_data_dir.is_some()
        || octos_config_dir.is_some()
        || octos_home.as_deref().is_some_and(|h| {
            normalize_for_compare(h) != normalize_for_compare(&default_data_dir())
        });

    let config_home = octos_config_dir.clone().unwrap_or_else(|| {
        if is_explicit {
            data_dir.clone()
        } else {
            xdg_config_home()
        }
    });
    // auth_home is GLOBAL: OCTOS_CONFIG_DIR if set, else XDG. NEVER data_dir.
    let auth_home = octos_config_dir.unwrap_or_else(xdg_config_home);

    // Normalize the RETURNED paths (expand a leading `~`, make absolute,
    // canonicalize-if-it-exists). Without this, an env value like
    // `OCTOS_HOME=~/x` or a relative `--data-dir foo` would propagate a literal
    // `~`/relative segment into the config/auth/state file paths.
    ConfigContext {
        config_home: normalize_for_return(&config_home),
        auth_home: normalize_for_return(&auth_home),
        data_dir: normalize_for_return(&data_dir),
        is_default: !is_explicit,
    }
}

/// Atomically write `bytes` to `dest` via a fresh `create_new` sibling temp file
/// (applying `mode` on Unix before rename), fsyncing before rename, and cleaning up on error.
///
/// The temp file is FRESH (`create_new` — never opens an existing path, so a
/// pre-planted file/symlink at the temp path causes a clean failure rather
/// than a truncate-and-write).
pub(crate) fn atomic_write_file(
    dest: &Path,
    bytes: &[u8],
    mode: Option<u32>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    /// Monotonic per-process counter for temp-file name uniqueness.
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        )
    })?;
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    // Unpredictable temp name in the destination directory (same filesystem →
    // atomic rename). Combining pid, a monotonic counter, and the nanosecond
    // clock keeps the name from being guessable so an attacker cannot
    // pre-plant a file/symlink that we would open-and-truncate.
    let tmp = parent.join(format!(
        ".{}.{}.{}.{}.tmp",
        dest.file_name()
            .map_or_else(|| "octos".to_string(), |n| n.to_string_lossy().into_owned()),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        // create_new(true) ⇒ O_CREAT|O_EXCL: fails if `tmp` already exists,
        // and applies `mode` atomically at creation on Unix (no looser-perm window).
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(m);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        // Defense in depth: re-assert the mode after creation in case a umask
        // or platform quirk loosened it. Failure here aborts the write.
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(m))?;
        }
        f.sync_all()
    })();
    // `fs::rename` overwrites an existing dest on Unix. Migration callers
    // (`atomic_copy_into`) already established `!dest.exists()` and run once at
    // startup, so the remaining window is negligible; keep the rename (atomic
    // same-fs swap).
    if let Err(err) = write_res.and_then(|()| std::fs::rename(&tmp, dest)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Atomically copy `src` into `dest`, non-destructively and idempotently.
///
/// Semantics (shared by config + auth migration):
/// * No-op (returns `false`) if `dest` already exists or `src` is missing —
///   we never overwrite a destination or invent a source.
/// * `mkdir -p` the destination's parent directory.
/// * Write into a temp file *in the destination directory*, `fsync` it, set
///   `mode` (Unix only) on the temp file before the rename so the final file
///   never exists with looser permissions, then `fs::rename` (atomic on the
///   same filesystem).
/// * Best-effort: any I/O error is swallowed and reported as `false` (the
///   legacy file is always left intact, so a failed migration degrades to
///   "config/auth still read from legacy" rather than data loss).
///
/// Returns `true` when a copy was performed.
pub(crate) fn atomic_copy_into(src: &Path, dest: &Path, mode: Option<u32>) -> bool {
    if dest.exists() || !src.exists() {
        return false;
    }
    std::fs::read(src)
        .ok()
        .is_some_and(|bytes| atomic_write_file(dest, &bytes, mode).is_ok())
}

/// Run the config + auth migrations for the given context. Idempotent and
/// best-effort. Call once at the command entrypoint.
///
/// * Config migration: only when `ctx.is_default`. Copies legacy
///   `~/.octos/config.json` → `ctx.config_home/config.json` (the XDG default).
///   Logs a one-line notice when the copy happens so the user knows their
///   config now lives at the XDG path. Legacy file is left intact.
/// * Auth migration: only when `ctx.auth_home` is the XDG default (i.e.
///   `OCTOS_CONFIG_DIR` is unset). Copies legacy `~/.octos/auth.json` →
///   `ctx.auth_home/auth.json` with mode `0600`. Never migrates host auth into
///   an `OCTOS_CONFIG_DIR` tenant directory. Legacy file is left intact.
pub fn run_migrations(ctx: &ConfigContext) {
    let legacy_root = default_data_dir();

    // `auth_home`/config XDG-default gating is derived from the resolved
    // context — NOT re-read from the environment — so the migration can never
    // diverge from what the resolver decided. `auth_home == xdg_config_home()`
    // holds exactly when `OCTOS_CONFIG_DIR` was unset, which is the only case
    // in which we touch the XDG location.
    let xdg = xdg_config_home();
    let auth_home_is_xdg_default = ctx.auth_home == xdg;

    // ── Config migration (default installs only) ──────────────────────
    if ctx.is_default {
        let legacy_config = legacy_root.join("config.json");
        let dest_config = ctx.config_home.join("config.json");
        if legacy_config != dest_config && atomic_copy_into(&legacy_config, &dest_config, None) {
            tracing::info!(
                from = %legacy_config.display(),
                to = %dest_config.display(),
                "migrated config.json to the XDG config directory (legacy copy left intact)"
            );
        }
    } else if auth_home_is_xdg_default {
        // Non-default via OCTOS_HOME (not OCTOS_CONFIG_DIR): config now lives in
        // the state dir. Surface a one-line notice so an
        // `OCTOS_HOME=~/projects/foo` user is not surprised their config lives
        // there. No copy — explicit dirs are isolated; this is informational.
        tracing::info!(
            config_home = %ctx.config_home.display(),
            "OCTOS_HOME override active: config.json is read/written under the state dir"
        );
    }

    // ── Auth migration (XDG-default auth_home only) ───────────────────
    if auth_home_is_xdg_default {
        let legacy_auth = legacy_root.join("auth.json");
        let dest_auth = ctx.auth_home.join("auth.json");
        if legacy_auth != dest_auth && atomic_copy_into(&legacy_auth, &dest_auth, Some(0o600)) {
            tracing::info!(
                from = %legacy_auth.display(),
                to = %dest_auth.display(),
                "migrated auth.json to the XDG config directory (mode 0600, legacy copy left intact)"
            );
        }
    }
}

/// Severity of a config/auth file placement or readability problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPlacementSeverity {
    Warn,
    Fail,
}

impl ConfigPlacementSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One detected config/auth placement or readability issue with an actionable fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPlacementIssue {
    pub kind: &'static str,
    pub severity: ConfigPlacementSeverity,
    pub expected: PathBuf,
    pub found: Option<PathBuf>,
    pub detail: String,
    pub fix: String,
}

const MAX_AUTH_FILE_CHECK_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PROFILE_DIR_SCAN: usize = 64;

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn push_unique_dir(seen: &mut Vec<PathBuf>, dir: &Path) -> bool {
    let norm = normalize_for_compare(dir);
    if seen.iter().any(|existing| existing == &norm) {
        return false;
    }
    seen.push(norm);
    true
}

fn check_auth_file_syntax(expected_auth: &Path, issues: &mut Vec<ConfigPlacementIssue>) {
    use std::io::Read as _;

    if !expected_auth.exists() {
        return;
    }
    let file = match std::fs::File::open(expected_auth) {
        Ok(file) => file,
        Err(err) => {
            issues.push(ConfigPlacementIssue {
                kind: "auth_unreadable",
                severity: ConfigPlacementSeverity::Fail,
                expected: expected_auth.to_path_buf(),
                found: Some(expected_auth.to_path_buf()),
                detail: format!(
                    "auth.json at {} cannot be read ({})",
                    expected_auth.display(),
                    err.kind()
                ),
                fix: format!(
                    "Fix permissions (chmod 0600 {}) or recreate it with `octos auth login`.",
                    expected_auth.display()
                ),
            });
            return;
        }
    };
    let mut buf = Vec::new();
    if let Err(err) = file.take(MAX_AUTH_FILE_CHECK_BYTES).read_to_end(&mut buf) {
        issues.push(ConfigPlacementIssue {
            kind: "auth_unreadable",
            severity: ConfigPlacementSeverity::Fail,
            expected: expected_auth.to_path_buf(),
            found: Some(expected_auth.to_path_buf()),
            detail: format!(
                "auth.json at {} could not be read ({})",
                expected_auth.display(),
                err.kind()
            ),
            fix: format!(
                "Verify {} is readable or recreate it with `octos auth login`.",
                expected_auth.display()
            ),
        });
        return;
    }
    // Report only line/column syntax location so no token bytes from a
    // half-edited or truncated auth.json can ever appear in diagnostics.
    match serde_json::from_slice::<serde_json::Value>(&buf) {
        Ok(value) if value.is_object() => {}
        Ok(_) => {
            issues.push(ConfigPlacementIssue {
                kind: "auth_invalid_json",
                severity: ConfigPlacementSeverity::Fail,
                expected: expected_auth.to_path_buf(),
                found: Some(expected_auth.to_path_buf()),
                detail: format!(
                    "auth.json at {} must contain a JSON object",
                    expected_auth.display()
                ),
                fix: format!(
                    "Recreate {} with `octos auth login`.",
                    expected_auth.display()
                ),
            });
        }
        Err(err) => {
            issues.push(ConfigPlacementIssue {
                kind: "auth_invalid_json",
                severity: ConfigPlacementSeverity::Fail,
                expected: expected_auth.to_path_buf(),
                found: Some(expected_auth.to_path_buf()),
                detail: format!(
                    "auth.json at {} is not valid JSON (line {}, column {})",
                    expected_auth.display(),
                    err.line(),
                    err.column()
                ),
                fix: format!(
                    "Fix the JSON syntax or recreate {} with `octos auth login`.",
                    expected_auth.display()
                ),
            });
        }
    }
}

fn detect_auth_placement_issues(
    auth_home: &Path,
    data_dir: &Path,
    issues: &mut Vec<ConfigPlacementIssue>,
) {
    let expected_auth = auth_home.join("auth.json");
    let expected_exists = expected_auth.exists();
    check_auth_file_syntax(&expected_auth, issues);

    let mut seen_dirs = vec![normalize_for_compare(auth_home)];
    let severity_when_misplaced = if expected_exists {
        ConfigPlacementSeverity::Warn
    } else {
        ConfigPlacementSeverity::Fail
    };

    if push_unique_dir(&mut seen_dirs, data_dir) {
        let candidate = data_dir.join("auth.json");
        if is_regular_file(&candidate) {
            issues.push(ConfigPlacementIssue {
                kind: "auth_misplaced",
                severity: severity_when_misplaced,
                expected: expected_auth.clone(),
                found: Some(candidate.clone()),
                detail: format!(
                    "Found auth.json at {}, but octos reads credentials from {} \
                     (auth.json is global and ignores --data-dir / OCTOS_HOME)",
                    candidate.display(),
                    expected_auth.display()
                ),
                fix: format!(
                    "Move {} to {}, or set OCTOS_CONFIG_DIR={}.",
                    candidate.display(),
                    expected_auth.display(),
                    data_dir.display()
                ),
            });
        }
    }

    let xdg = xdg_config_home();
    if !expected_exists && push_unique_dir(&mut seen_dirs, &xdg) {
        let candidate = xdg.join("auth.json");
        if is_regular_file(&candidate) {
            issues.push(ConfigPlacementIssue {
                kind: "auth_misplaced",
                severity: ConfigPlacementSeverity::Fail,
                expected: expected_auth.clone(),
                found: Some(candidate.clone()),
                detail: format!(
                    "Found auth.json at {}, but OCTOS_CONFIG_DIR directs octos to read {}",
                    candidate.display(),
                    expected_auth.display()
                ),
                fix: format!(
                    "Copy {} to {}, or unset OCTOS_CONFIG_DIR.",
                    candidate.display(),
                    expected_auth.display()
                ),
            });
        }
    }

    if !expected_exists
        && let Some(legacy) = legacy_data_dir()
        && push_unique_dir(&mut seen_dirs, &legacy)
    {
        let candidate = legacy.join("auth.json");
        if is_regular_file(&candidate) {
            issues.push(ConfigPlacementIssue {
                kind: "auth_misplaced",
                severity: ConfigPlacementSeverity::Fail,
                expected: expected_auth.clone(),
                found: Some(candidate.clone()),
                detail: format!(
                    "Found legacy auth.json at {}, but octos reads credentials from {}",
                    candidate.display(),
                    expected_auth.display()
                ),
                fix: format!(
                    "Move {} to {}, or run `octos auth login`.",
                    candidate.display(),
                    expected_auth.display()
                ),
            });
        }
    }

    let profiles_dir = data_dir.join("profiles");
    if std::fs::symlink_metadata(&profiles_dir).is_ok_and(|meta| meta.file_type().is_dir())
        && let Ok(entries) = std::fs::read_dir(&profiles_dir)
    {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                std::fs::symlink_metadata(&path)
                    .ok()
                    .filter(|meta| meta.file_type().is_dir())
                    .map(|_| path)
            })
            .collect();
        dirs.sort();
        for profile_dir in dirs.into_iter().take(MAX_PROFILE_DIR_SCAN) {
            let candidate = profile_dir.join("auth.json");
            if is_regular_file(&candidate) {
                issues.push(ConfigPlacementIssue {
                    kind: "auth_misplaced_profile",
                    severity: severity_when_misplaced,
                    expected: expected_auth.clone(),
                    found: Some(candidate.clone()),
                    detail: format!(
                        "Found auth.json inside profile directory {}; \
                         octos does not read per-profile auth.json files",
                        candidate.display()
                    ),
                    fix: format!(
                        "Move credentials into {} via `octos auth login`, \
                         or store per-profile API keys in the profile's env_vars.",
                        expected_auth.display()
                    ),
                });
            }
        }
    }
}

/// Detect misplaced or unreadable `auth.json` / `config.json` files for `ctx`.
///
/// Read-only and secret-safe: never reads or echoes credential values.
pub fn detect_config_placement_issues(ctx: &ConfigContext) -> Vec<ConfigPlacementIssue> {
    let mut issues = Vec::new();
    detect_auth_placement_issues(&ctx.auth_home, &ctx.data_dir, &mut issues);

    let expected_cfg = ctx.config_home.join("config.json");
    if !expected_cfg.exists() {
        let mut seen_dirs = vec![normalize_for_compare(&ctx.config_home)];
        let mut candidates = vec![xdg_config_home(), ctx.data_dir.clone()];
        if !ctx.is_default
            && let Some(legacy) = legacy_data_dir()
        {
            candidates.push(legacy);
        }
        for dir in candidates {
            if push_unique_dir(&mut seen_dirs, &dir) {
                let candidate = dir.join("config.json");
                if is_regular_file(&candidate) {
                    issues.push(ConfigPlacementIssue {
                        kind: "config_misplaced",
                        severity: ConfigPlacementSeverity::Warn,
                        expected: expected_cfg.clone(),
                        found: Some(candidate.clone()),
                        detail: format!(
                            "Found config.json at {}, but octos reads configuration from {}",
                            candidate.display(),
                            expected_cfg.display()
                        ),
                        fix: format!(
                            "Move {} to {}, or align OCTOS_HOME / OCTOS_CONFIG_DIR / --data-dir.",
                            candidate.display(),
                            expected_cfg.display()
                        ),
                    });
                }
            }
        }
    }

    issues
}

/// Return a concise, actionable hint when `auth.json` is misplaced or invalid
/// relative to `auth_home` and an optional `data_dir` override.
pub fn misplaced_auth_hint(auth_home: &Path, data_dir: Option<&Path>) -> Option<String> {
    let resolved_data_dir = match data_dir {
        Some(dir) => dir.to_path_buf(),
        None => resolve_config_context(None).data_dir,
    };
    let mut issues = Vec::new();
    detect_auth_placement_issues(auth_home, &resolved_data_dir, &mut issues);
    issues
        .into_iter()
        .next()
        .map(|issue| format!("{}. Fix: {}", issue.detail, issue.fix))
}

/// Append a misplaced/invalid `auth.json` hint to `message` when one applies
/// and `message` does not already mention `auth.json`.
pub fn append_misplaced_auth_hint(
    mut message: String,
    auth_home: &Path,
    data_dir: Option<&Path>,
) -> String {
    if !message.contains("auth.json")
        && let Some(hint) = misplaced_auth_hint(auth_home, data_dir)
    {
        if !message.ends_with('.') {
            message.push('.');
        }
        message.push(' ');
        message.push_str(&hint);
    }
    message
}

/// Log and (optionally) print config/auth placement diagnostics on startup.
pub fn report_config_placement_issues(ctx: &ConfigContext, emit_stderr: bool) {
    for issue in detect_config_placement_issues(ctx) {
        let found = issue
            .found
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        tracing::warn!(
            kind = issue.kind,
            severity = issue.severity.as_str(),
            expected = %issue.expected.display(),
            found = %found,
            fix = %issue.fix,
            "{}",
            issue.detail
        );
        if emit_stderr {
            eprintln!(
                "[octos] {}: {}. Fix: {}",
                issue.severity.as_str(),
                issue.detail,
                issue.fix
            );
        }
    }
}

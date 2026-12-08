//! Platform-neutral secret store for API keys (#2234).
//!
//! Backends, selected at compile time:
//! * **macOS** — the login keychain via the `security` CLI. This bypasses
//!   application-level ACL prompts that would block on headless servers (the
//!   `keyring` crate's native API requires GUI confirmation for new
//!   applications). SSH sessions may need [`unlock`] with the login password
//!   first (see the macOS notes below).
//! * **Linux** — a file-backed store under `<octos home>/secrets` (directory
//!   0700, one file per key 0600): the lowest-dependency option that works in
//!   headless sessions with no D-Bus / Secret Service. [`unlock`] is a no-op.
//! * **Other platforms** — [`set_secret`] / [`get_secret`] / [`delete_secret`]
//!   return an explicit "secret store unsupported" error. There is never a
//!   silent fallback to plaintext profile config.

use std::collections::HashMap;

use eyre::Result;
// #2258 — `wrap_err` is only used by the macOS-gated helpers below; keep the
// trait import gated too so Linux clippy (unused_imports) and macOS rustc agree.
#[cfg(target_os = "macos")]
use eyre::WrapErr;

/// Sentinel prefix stored in profile `env_vars` to indicate that the real
/// secret lives in the macOS Keychain.
///
/// Two forms exist:
/// - **bare** `"keychain:"` — legacy / single-account: the keychain account is
///   the env-var name itself. Still read for backward compatibility.
/// - **scoped** `"keychain:<account>"` — the suffix is the exact keychain
///   account to read, which lets per-profile secrets (e.g. each tenant's Vertex
///   service account) live under distinct accounts so saves can't collide.
pub const KEYCHAIN_MARKER: &str = "keychain:";

/// Env-var credentials that must live in the OS keychain, never in plaintext
/// profile config (each carries a private key — e.g. the Vertex service-account
/// JSON). Stored under per-profile [`scoped_account`]s so tenants can't collide.
///
/// Lives here (not in the `api`-gated module) so non-API CLI commands
/// (`octos auth set-key/keys/remove-key`) can scope the same set consistently.
pub const KEYCHAIN_BACKED_ENV_VARS: &[&str] = &["VERTEX_SA_JSON"];

/// Whether `value` is a raw Google service-account JSON (i.e. carries a private
/// key). Detected by **content**, not by the env-var name, so the credential is
/// protected even when stored under a non-whitelisted name (e.g. a dashboard
/// "Custom" provider that derives `VERTEX_API_KEY`).
pub fn is_service_account_json(value: &str) -> bool {
    let v = value.trim_start();
    v.starts_with('{') && value.contains("\"private_key\"") && value.contains("service_account")
}

/// Whether the stored env var (`key` = `value`) holds a raw secret that must be
/// relocated into the keychain before persisting: a declared keychain-backed var
/// holding a raw value, OR any var whose value is a service-account JSON. The
/// content check closes the bypass of saving the SA key under a custom name.
pub fn needs_keychain_relocation(key: &str, value: &str) -> bool {
    is_service_account_json(value)
        || (KEYCHAIN_BACKED_ENV_VARS.contains(&key) && value.trim_start().starts_with('{'))
}

/// Whether `value` is any keychain marker (bare or scoped).
pub fn is_marker(value: &str) -> bool {
    value.starts_with(KEYCHAIN_MARKER)
}

/// The keychain account name for `env_var` scoped to `profile_id`. Distinct
/// profiles get distinct accounts, so two profiles saving different secrets
/// under the same env var no longer overwrite a single shared keychain item.
pub fn scoped_account(env_var: &str, profile_id: &str) -> String {
    format!("{env_var}::{profile_id}")
}

/// Build the marker stored in profile config for a given keychain `account`.
pub fn marker_for(account: &str) -> String {
    format!("{KEYCHAIN_MARKER}{account}")
}

/// The keychain account a marker `value` points at: the scoped suffix when
/// present, else `fallback_name` (the env-var name) for a legacy bare marker.
pub fn marker_account<'a>(value: &'a str, fallback_name: &'a str) -> &'a str {
    value
        .strip_prefix(KEYCHAIN_MARKER)
        .filter(|account| !account.is_empty())
        .unwrap_or(fallback_name)
}

/// The service name used for all octos keychain entries (macOS backend).
#[cfg(target_os = "macos")]
const SERVICE: &str = "octos";

/// Human-readable name of the active secret-store backend.
pub fn backend_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos-keychain"
    }
    #[cfg(target_os = "linux")]
    {
        "linux-file"
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        "unsupported"
    }
}

macro_rules! dispatch_secret_store {
    ($test_expr:expr, $macos_expr:expr, $linux_expr:expr, $other_expr:expr) => {{
        #[cfg(any(test, feature = "test-util"))]
        if test_store::root().is_some() {
            return $test_expr;
        }
        #[cfg(target_os = "macos")]
        {
            $macos_expr
        }
        #[cfg(target_os = "linux")]
        {
            $linux_expr
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            $other_expr
        }
    }};
}

/// Whether a secret-store backend exists on this platform.
pub fn is_available() -> bool {
    dispatch_secret_store!(true, true, linux_file::is_available(), false)
}

/// Explicit error for platforms with no secret-store backend (#2234).
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn unsupported_store_error(op: &str) -> eyre::Report {
    // TODO(#2234): implement a native Windows secret store (keyring/windows-native).
    // The workarounds are real today (#2415) for plain API keys: non-marker
    // `env_vars` values pass through unresolved, and `api_key_env` reads the
    // process environment. (Service-account JSON is different: the dashboard
    // refuses a plaintext SA value when no store exists.)
    eyre::eyre!(
        "secret store unsupported on {} ({op} failed); store plain API keys \
         in the process environment or the profile's `env_vars` instead \
         (both are read without the secret store; see `octos auth keys`)",
        std::env::consts::OS
    )
}

/// Unlock the login keychain so subsequent operations succeed from SSH.
///
/// No-op on Linux (the file store has no lock); unsupported elsewhere.
pub fn unlock(password: &str) -> Result<()> {
    // The file-backed store is always usable when the home dir resolves;
    // there is no keychain lock to open.
    let _ = password;
    dispatch_secret_store!(
        Ok(()),
        macos_unlock(password),
        Ok(()),
        Err(unsupported_store_error("unlock"))
    )
}

/// Store a secret in the platform secret store.
pub fn set_secret(name: &str, secret: &str) -> Result<()> {
    let _ = (name, secret);
    dispatch_secret_store!(
        test_store::set_secret(name, secret),
        macos_set_secret(name, secret),
        linux_file::set_secret(name, secret),
        Err(unsupported_store_error("set_secret"))
    )
}

/// Retrieve a secret from the platform secret store.
///
/// Returns `Ok(Some(secret))` on success, `Ok(None)` if not found,
/// or `Err` on unexpected failures (keychain locked, etc.).
pub fn get_secret(name: &str) -> Result<Option<String>> {
    let _ = name;
    dispatch_secret_store!(
        test_store::get_secret(name),
        macos_get_secret(name),
        linux_file::get_secret(name),
        Err(unsupported_store_error("get_secret"))
    )
}

/// Delete a secret from the platform secret store.
///
/// Returns `Ok(true)` if deleted, `Ok(false)` if not found.
pub fn delete_secret(name: &str) -> Result<bool> {
    let _ = name;
    dispatch_secret_store!(
        test_store::delete_secret(name),
        macos_delete_secret(name),
        linux_file::delete_secret(name),
        Err(unsupported_store_error("delete_secret"))
    )
}

/// Check if the secret store is accessible (unlocked / usable).
pub fn is_accessible() -> bool {
    dispatch_secret_store!(
        test_store::is_accessible(),
        macos_is_accessible(),
        linux_file::is_accessible(),
        false
    )
}

// ── Linux file-backed store ────────────────────────────────────────────────
//
// `<octos home>/secrets/<account>` — one file per secret, 0600, directory
// 0700. The root mirrors the `ProfileStore::octos_home_dir()` the CLI auth
// commands use (`~/.octos`): same resolver, `secrets/` sibling of `profiles/`.
#[cfg(any(target_os = "linux", all(any(test, feature = "test-util"), unix)))]
pub(crate) mod linux_file {
    use std::io::{Read as _, Write as _};
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;

    use eyre::{Result, WrapErr};
    use rustix::fs::{
        AtFlags, Mode, OFlags, fchmod, fsync, mkdirat, open, openat, renameat, unlinkat,
    };

    const DIR_MODE: Mode = Mode::RWXU;
    const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

    /// The secrets root: `<octos home>/secrets`, with the octos home resolved
    /// exactly as `ProfileStore::octos_home_dir()` does for the CLI auth
    /// commands (`~/.octos`).
    fn secrets_root() -> Result<PathBuf> {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(dir) = super::test_store::root() {
            return Ok(dir);
        }
        let home = dirs::home_dir()
            .ok_or_else(|| eyre::eyre!("cannot determine home directory for the secret store"))?;
        Ok(home.join(".octos").join("secrets"))
    }

    /// Account names are env-var names or `<ENV>::<profile_id>`; reject
    /// anything that could escape the secrets directory.
    fn validate_name(name: &str) -> Result<()> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            eyre::bail!("invalid secret account name: {name:?}");
        }
        Ok(())
    }

    fn open_root(create: bool) -> Result<Option<OwnedFd>> {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = secrets_root()?;
        let parent = root
            .parent()
            .ok_or_else(|| eyre::eyre!("secret root has no parent"))?;
        let leaf = root
            .file_name()
            .ok_or_else(|| eyre::eyre!("secret root has no name"))?;
        if create {
            // The production parent is ~/.octos. Refuse a symlink at that
            // boundary below, rather than following it while chmod'ing secrets.
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .wrap_err_with(|| {
                    format!("failed to create secret-store parent: {}", parent.display())
                })?;
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let parent = match open(parent, flags, Mode::empty()) {
            Ok(parent) => parent,
            Err(error) if !create && error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("failed to open secret-store parent for {}", root.display())
                });
            }
        };
        if create {
            match mkdirat(&parent, leaf, DIR_MODE) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!("failed to create secrets dir: {}", root.display())
                    });
                }
            }
        }
        let dir = match openat(&parent, leaf, flags, Mode::empty()) {
            Ok(dir) => dir,
            Err(error) if !create && error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("failed to open secrets dir: {}", root.display()));
            }
        };
        if create {
            // Restrict the opened inode, never a path that could be swapped.
            fchmod(&dir, DIR_MODE).wrap_err("failed to restrict secrets directory")?;
        }
        Ok(Some(dir))
    }

    #[cfg(target_os = "linux")]
    pub fn is_available() -> bool {
        secrets_root().is_ok()
    }

    pub fn is_accessible() -> bool {
        open_root(true).is_ok()
    }

    pub fn set_secret(name: &str, secret: &str) -> Result<()> {
        validate_name(name)?;
        let dir = open_root(true)?.expect("create opens a directory or returns an error");
        let temporary = format!(".secret-{}.tmp", uuid::Uuid::new_v4());
        let fd = openat(
            &dir,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        )
        .wrap_err("failed to create private temporary secret file")?;
        let mut file = std::fs::File::from(fd);
        let written = (|| -> Result<()> {
            // Creation can only be MORE restrictive under umask. Restore the
            // owner's read/write bits on this opened inode before writing.
            fchmod(&file, FILE_MODE).wrap_err("failed to restrict secret file")?;
            file.write_all(secret.as_bytes())
                .wrap_err("failed to write secret file")?;
            file.sync_all().wrap_err("failed to sync secret file")?;
            // All operations use the SAME directory fd, even if its path is
            // concurrently renamed. Rename replaces a symlink/hardlink itself;
            // it never truncates another inode or exposes a partially written key.
            renameat(&dir, temporary.as_str(), &dir, name)
                .wrap_err("failed to replace secret file")?;
            fsync(&dir).wrap_err("failed to sync secret directory")?;
            Ok(())
        })();
        if written.is_err() {
            let _ = unlinkat(&dir, temporary.as_str(), AtFlags::empty());
        }
        written?;
        Ok(())
    }

    pub fn get_secret(name: &str) -> Result<Option<String>> {
        validate_name(name)?;
        let Some(dir) = open_root(false)? else {
            return Ok(None);
        };
        let fd = match openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
            Err(error) => return Err(error).wrap_err("failed to open secret file"),
        };
        let mut file = std::fs::File::from(fd);
        if !file.metadata()?.is_file() {
            eyre::bail!("secret account is not a regular file");
        }
        let mut value = String::new();
        file.read_to_string(&mut value)
            .wrap_err("failed to read UTF-8 secret file")?;
        Ok(Some(value))
    }

    pub fn delete_secret(name: &str) -> Result<bool> {
        validate_name(name)?;
        let Some(dir) = open_root(false)? else {
            return Ok(false);
        };
        match unlinkat(&dir, name, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(error) if error == rustix::io::Errno::NOENT => Ok(false),
            Err(error) => Err(error).wrap_err("failed to delete secret file"),
        }
    }
}

/// Explicit, thread-local test backend on EVERY host; never a no-op that falls
/// through to the login Keychain. Keep the tempdir alive until the guard drops.
#[cfg(any(test, feature = "test-util"))]
mod test_store {
    use std::path::PathBuf;

    thread_local! {
        static ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn root() -> Option<PathBuf> {
        ROOT.with(|slot| slot.borrow().clone())
    }

    /// Redirect the thread-local credential store root for tests. `None`
    /// restores the default backend.
    pub fn override_root(root: Option<PathBuf>) {
        ROOT.with(|slot| *slot.borrow_mut() = root);
    }

    #[cfg(unix)]
    pub(super) use super::linux_file::{delete_secret, get_secret, is_accessible, set_secret};

    // Unsupported production hosts still need an explicitly isolated fixture
    // backend. Encode account names (scoped names contain ':' on Windows).
    #[cfg(not(unix))]
    fn path(name: &str) -> eyre::Result<PathBuf> {
        let root = root().expect("test backend requires an explicit override");
        std::fs::create_dir_all(&root)?;
        let leaf: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
        Ok(root.join(format!("fixture-{leaf}")))
    }

    #[cfg(not(unix))]
    pub(super) fn set_secret(name: &str, value: &str) -> eyre::Result<()> {
        Ok(std::fs::write(path(name)?, value)?)
    }

    #[cfg(not(unix))]
    pub(super) fn get_secret(name: &str) -> eyre::Result<Option<String>> {
        match std::fs::read_to_string(path(name)?) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(not(unix))]
    pub(super) fn delete_secret(name: &str) -> eyre::Result<bool> {
        match std::fs::remove_file(path(name)?) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(not(unix))]
    pub(super) fn is_accessible() -> bool {
        root().is_some_and(|root| std::fs::create_dir_all(root).is_ok())
    }
}

/// Upper bound for one `security` call. A locked login keychain in a
/// session with no GUI (e.g. SSH) makes `security` wait for an unlock dialog
/// that never appears; without a bound, `octos init` and every other caller
/// hang forever.
#[cfg(target_os = "macos")]
const SECURITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Run the `security` CLI with no stdin and a hard timeout. On timeout the
/// child is killed and reaped, so it cannot outlive the caller and keep an
/// SSH session's output pipes open.
#[cfg(target_os = "macos")]
fn run_security(args: &[&str]) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    use std::process::Stdio;

    let mut child = std::process::Command::new("security")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + SECURITY_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "`security {}` did not finish within {}s (keychain locked with no GUI to unlock it?)",
                    args.first().copied().unwrap_or_default(),
                    SECURITY_TIMEOUT.as_secs()
                ),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // `security` output is a few lines at most, well under the pipe buffer,
    // so reading after exit cannot deadlock.
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_end(&mut stdout)?;
    }
    if let Some(mut err) = child.stderr.take() {
        err.read_to_end(&mut stderr)?;
    }
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Unlock the login keychain so subsequent operations succeed from SSH.
///
/// Also disables auto-lock so the keychain stays unlocked until reboot.
#[cfg(target_os = "macos")]
fn macos_unlock(password: &str) -> Result<()> {
    let home = std::env::var("HOME").unwrap_or_default();
    let keychain_path = format!("{home}/Library/Keychains/login.keychain-db");
    let out = run_security(&["unlock-keychain", "-p", password, &keychain_path])
        .wrap_err("failed to run security unlock-keychain")?;
    eyre::ensure!(
        out.status.success(),
        "failed to unlock keychain: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Disable auto-lock so it stays unlocked until reboot
    let _ = run_security(&["set-keychain-settings", &keychain_path]);
    Ok(())
}

/// Store a secret in the macOS Keychain.
///
/// Uses `security add-generic-password` which works without GUI prompts.
/// Handles updates by deleting existing entries first.
#[cfg(target_os = "macos")]
fn macos_set_secret(name: &str, secret: &str) -> Result<()> {
    // Replace = delete-before-add; only a not-found delete may be ignored,
    // a real delete failure stops here (issue #3494).
    macos_delete_secret(name)?;

    // Add new entry
    let out = run_security(&[
        "add-generic-password",
        "-s",
        SERVICE,
        "-a",
        name,
        "-w",
        secret,
    ])
    .wrap_err("failed to run security add-generic-password")?;
    eyre::ensure!(
        out.status.success(),
        "failed to store {name} in keychain: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// `security find-generic-password -w` prints the password as a **hex string**
/// (no marker) whenever it contains non-printable bytes — notably the newlines
/// in a service-account JSON. Decode that back to text.
///
/// Decoding is deliberately scoped to the multi-line case: we only decode when
/// the whole string is even-length ASCII hex, the bytes are valid UTF-8, AND
/// the decoded text contains a newline. `security` hex-encodes a stored secret
/// *only* when it can't emit it verbatim on one line (i.e. it has newlines), so
/// a single-line secret that happens to be valid even-length ASCII hex (e.g.
/// `41424344`) was returned as-is and must NOT be decoded — doing so would
/// silently corrupt it into `ABCD`. Requiring a newline removes that ambiguity.
#[cfg(target_os = "macos")]
fn decode_security_hex(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() < 2 || s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect();
    let decoded = String::from_utf8(bytes?).ok()?;
    // Only a genuinely multi-line secret would have been hex-encoded by
    // `security`; refuse single-line values to avoid corrupting hex-shaped keys.
    decoded.contains('\n').then_some(decoded)
}

/// Retrieve a secret from the macOS Keychain.
///
/// Returns `Ok(Some(secret))` on success, `Ok(None)` if not found,
/// or `Err` on unexpected failures (keychain locked, etc.).
///
/// Uses a 3-second timeout to prevent hanging on headless servers.
#[cfg(target_os = "macos")]
fn macos_get_secret(name: &str) -> Result<Option<String>> {
    let name_owned = name.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run_security(&[
            "find-generic-password",
            "-s",
            SERVICE,
            "-a",
            &name_owned,
            "-w",
        ]));
    });

    match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(Ok(out)) if out.status.success() => {
            let secret = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if secret.is_empty() {
                Ok(None)
            } else {
                // `security` may have hex-encoded a multi-line secret (e.g. SA JSON).
                Ok(Some(decode_security_hex(&secret).unwrap_or(secret)))
            }
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("could not be found") || err.contains("SecKeychainSearchCopyNext") {
                Ok(None)
            } else {
                Err(eyre::eyre!("keychain lookup failed for {name}: {err}"))
            }
        }
        Ok(Err(e)) => Err(eyre::eyre!("failed to run security command: {e}")),
        Err(_) => Err(eyre::eyre!(
            "keychain lookup timed out for {name} (keychain may be locked)"
        )),
    }
}

/// Delete a secret from the macOS Keychain.
///
/// Returns `Ok(true)` if deleted, `Ok(false)` if not found.
#[cfg(target_os = "macos")]
/// `security delete-generic-password` exit 44 = errSecItemNotFound: the
/// replace path may ignore ONLY that; every other failure (locked
/// keychain, permission, malformed input) is a real error and must not be
/// silently swallowed before the add (issue #3494).
fn macos_delete_secret(name: &str) -> Result<bool> {
    let mut deleted = false;
    loop {
        let out = run_security(&["delete-generic-password", "-s", SERVICE, "-a", name])
            .wrap_err("failed to run security delete-generic-password")?;
        if out.status.success() {
            deleted = true;
            continue;
        }
        if out.status.code() == Some(44) {
            return Ok(deleted);
        }
        eyre::bail!(
            "security delete-generic-password failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
}

/// Check if the keychain is accessible (unlocked).
#[cfg(target_os = "macos")]
fn macos_is_accessible() -> bool {
    // Try to add and immediately delete a test entry
    match run_security(&[
        "add-generic-password",
        "-s",
        "octos-access-test",
        "-a",
        "test",
        "-w",
        "test",
    ]) {
        Ok(o) if o.status.success() => {
            // Clean up
            let _ = run_security(&[
                "delete-generic-password",
                "-s",
                "octos-access-test",
                "-a",
                "test",
            ]);
            true
        }
        // "already exists" also means accessible
        Ok(o) => String::from_utf8_lossy(&o.stderr).contains("already exists"),
        Err(_) => false,
    }
}

/// Resolve a single env var value: if it equals [`KEYCHAIN_MARKER`],
/// look up the real secret from the Keychain.  Otherwise return the
/// value as-is.
///
/// On keychain failure, logs a warning and returns `None`.
pub fn resolve_value(name: &str, value: &str) -> Option<String> {
    if !is_marker(value) {
        return Some(value.to_string());
    }
    // Scoped markers carry the account in the suffix; bare ones fall back to the
    // env-var name. This keeps existing single-account entries working.
    let account = marker_account(value, name);
    match get_secret(account) {
        Ok(Some(secret)) => Some(secret),
        Ok(None) => {
            tracing::warn!(
                var = %name,
                account = %account,
                "keychain marker found but no secret stored in keychain"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                var = %name,
                account = %account,
                error = %e,
                "failed to read secret from keychain, skipping"
            );
            None
        }
    }
}

/// Resolve all `"keychain:"` markers in an env_vars map.
///
/// Returns a new `HashMap` with real secrets substituted in.
/// Entries that fail to resolve are omitted (logged as warnings).
pub fn resolve_env_vars(env_vars: &HashMap<String, String>) -> HashMap<String, String> {
    env_vars
        .iter()
        .filter_map(|(k, v)| resolve_value(k, v).map(|rv| (k.clone(), rv)))
        .collect()
}

#[cfg(any(test, feature = "test-util"))]
pub use test_store::override_root as test_override_secrets_root;

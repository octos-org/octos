//! [`WorkerGrant`] — the operator-supplied capability grant for one fleet
//! task-worker.
//!
//! PR A of the fleet kernel replaces the worker's HARDCODED permissions (a
//! fixed closed registry + `allow_network=false`) with an explicit grant the
//! master provisions per task, exactly as a human operator would: which
//! network it may reach (per-host allowlist), which tools it may hold, and
//! which filesystem paths it may touch. The default is **least privilege** —
//! an unspecified grant is [`WorkerGrant::minimal`], byte-for-byte today's
//! closed worker (no network, the base file tools, workspace-write) — and the
//! master EXPANDS it explicitly, per task.
//!
//! This type is deliberately a **plain serde value** with no baked-in
//! immutability: PR B (mid-task escalation) will let a worker request more and
//! the master REPLACE the grant with a wider one; nothing here forecloses that.
//!
//! The type lives in `octos-fleet` (zero `octos-agent` dependency) so it can
//! persist on the durable [`crate::PlanTask`]. The host-side realisation — how
//! `fs` maps to `EffectivePermissions` and how a tool name is built — lives in
//! `octos-fleet-worker`, which owns the tool catalog.

use serde::{Deserialize, Serialize};

/// The base replay-safe file tools every closed worker holds by default —
/// today's `ALLOWED` seven. Each is idempotent-enough to re-run headless and
/// none blocks on human input. [`WorkerGrant::minimal`] grants exactly these.
pub const BASE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "glob",
    "grep",
    "list_dir",
    "shell",
];

/// Every tool a master MAY grant a worker in PR A: the base file tools plus the
/// network content tools. A grant naming anything outside this catalog is
/// rejected at validation — the operator cannot grant a tool the host cannot
/// build. Extensible (message/etc.) in later PRs.
pub const GRANTABLE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "glob",
    "grep",
    "list_dir",
    "shell",
    "cargo_fetch",
    "web_fetch",
    "web_search",
];

/// The network content tools — buildable ONLY under a network grant (`Hosts`
/// or `Full`). Granting one under [`NetworkGrant::None`] is an incoherent grant
/// (a network tool with no network) and is rejected at validation.
pub const WEB_TOOLS: &[&str] = &["cargo_fetch", "web_fetch", "web_search"];

/// The network egress a worker is granted.
///
/// - [`NetworkGrant::None`] — zero network: the sandbox blocks egress and no
///   web tool is built.
/// - [`NetworkGrant::Hosts`] — the sandbox still blocks RAW egress (the shell
///   cannot `curl`); the only network path is the granted web tools, which
///   enforce this per-host allowlist (on top of the private-IP block). This is
///   how a per-host allowance is made REAL rather than cosmetic.
/// - [`NetworkGrant::Full`] — raw egress on (`allow_network=true`): the shell
///   can reach the network (git/npm/etc.) and web tools are unrestricted (the
///   private-IP block still applies).
///
/// **v1 limitation (raw network is all-or-nothing).** Per-host filtering of
/// RAW network (e.g. `git clone`/`npm` to only certain hosts) needs an egress
/// proxy the kernel does not yet run. `Hosts` therefore covers HTTP(S) via the
/// web tools ONLY; `Full` is unfiltered raw egress. Documented, not solved in
/// PR A.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkGrant {
    #[default]
    None,
    Hosts(Vec<String>),
    Full,
}

impl NetworkGrant {
    /// Whether the SANDBOX is given raw egress (`allow_network`). Only `Full`.
    /// `Hosts` deliberately keeps raw egress OFF — its allowance is realised
    /// solely through the granted web tools' host allowlist, so the shell can
    /// never `curl` past the allowlist. `None` is off.
    pub fn allows_raw_egress(&self) -> bool {
        matches!(self, NetworkGrant::Full)
    }

    /// The host allowlist a granted web tool must enforce, if any.
    /// `Hosts(hosts)` → `Some(hosts)`; `Full` → `None` (unrestricted, the
    /// private-IP block still applies); `None` → `None` (no web tool is built).
    pub fn web_allowlist(&self) -> Option<&[String]> {
        match self {
            NetworkGrant::Hosts(hosts) => Some(hosts),
            _ => None,
        }
    }

    /// Whether this grant permits building the web (network) tools at all.
    pub fn permits_web_tools(&self) -> bool {
        !matches!(self, NetworkGrant::None)
    }
}

/// The filesystem reach a worker is granted.
///
/// **Deliberately COARSE in v1.** The native file tools' confinement is a
/// binary [`crate::policy`-style] scope (`Workspace | Host`) with no per-path
/// allowlist, so an honest grant is binary too:
///
/// - [`FsGrant::Workspace`] (the default) — the worker may read+write ONLY its
///   own attempt working directory. This is byte-for-byte today's closed
///   worker.
/// - [`FsGrant::Host`] — the worker may read+write the WHOLE daemon-user
///   filesystem (fleet data/config included). This is a broad, EXPLICIT
///   operator choice — grant it only when a task genuinely needs host access.
///
/// **v1 limitation (no per-path FS scoping).** A narrow "these specific paths,
/// distinct read vs write" grant is NOT expressible against the binary native
/// scope, so it is a FOLLOW-UP (it needs a native-tool path-allowlist model,
/// exactly like per-host filtering of raw network needs an egress proxy). This
/// enum does not PRETEND to offer narrow paths — `Host` is all-or-nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FsGrant {
    /// Confined to the worker's own cwd (read+write). The least-privilege
    /// default.
    #[default]
    Workspace,
    /// Full daemon-user filesystem read+write. An explicit, broad operator
    /// grant.
    Host,
}

impl FsGrant {
    /// Whether this grant reaches beyond the worker's own cwd (full host r/w).
    pub fn is_host(&self) -> bool {
        matches!(self, FsGrant::Host)
    }
}

/// The whole operator grant for one worker: network + tools + filesystem.
///
/// `#[serde(default)]` on every field means an OLD persisted task (written
/// before grants existed) — or a master that specifies nothing — loads as
/// [`WorkerGrant::minimal`], preserving least-privilege by default and keeping
/// old records readable without a schema bump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerGrant {
    /// Network egress. Default [`NetworkGrant::None`].
    #[serde(default)]
    pub network: NetworkGrant,
    /// The tools the worker may hold. Default [`BASE_TOOLS`].
    #[serde(default = "base_tools_vec")]
    pub tools: Vec<String>,
    /// Filesystem reach. Default [`FsGrant::Workspace`] (cwd-only).
    #[serde(default)]
    pub fs: FsGrant,
    /// #1976 — per-path WRITE fence: a workspace-relative path allowlist the
    /// worker may write; everything else in the workspace is read-only.
    /// `None` (the default, and every pre-#1976 record) = no fence — the
    /// binary `fs` scope alone governs writes, byte-for-byte the old worker.
    /// `Some(vec![])` is a coherent READ-ONLY fence (write nothing).
    ///
    /// v1 pattern syntax (validated by [`WorkerGrant::validate`], enforced by
    /// [`validate_write_path_pattern`]): relative paths with `/` separators,
    /// `*` (any within one segment) and `?` (one char within a segment)
    /// wildcards, literal everything else. NO `**`, `[...]`, `{...}` — the
    /// syntax is deliberately the intersection the tool-layer matcher
    /// (globset, `literal_separator`) and the sandbox translation (SBPL
    /// regex) express IDENTICALLY, so the two layers can never disagree
    /// about what is granted. Only coherent with [`FsGrant::Workspace`].
    ///
    /// `skip_serializing_if`: an unfenced grant serializes in the exact
    /// pre-#1976 shape, so old readers of new records see no new keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_paths: Option<Vec<String>>,
    /// #1976 — `create_only`: allowlisted paths may be CREATED but never
    /// overwritten / edited / deleted (`O_CREAT|O_EXCL` semantics at the file
    /// tools; `edit_file` is refused outright, allowlisted or not). Only
    /// meaningful with a non-empty `write_paths` (validated). The sandbox
    /// layer enforces the PATH fence only — no OS backend can distinguish
    /// create-vs-overwrite, so the no-overwrite half of `create_only` is
    /// tool-layer enforced (documented degradation, see
    /// `octos_agent::sandbox::SandboxConfig::write_allow_globs`).
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub create_only: bool,
    /// Separate opt-in to read host `CARGO_REGISTRIES_*` credentials. Network
    /// and artifact-write grants never imply access to those secrets.
    #[serde(default, skip_serializing_if = "core::ops::Not::not")]
    pub cargo_registry_credentials: bool,
}

fn base_tools_vec() -> Vec<String> {
    BASE_TOOLS.iter().map(|s| (*s).to_string()).collect()
}

impl Default for WorkerGrant {
    fn default() -> Self {
        Self::minimal()
    }
}

impl WorkerGrant {
    /// The least-privilege grant == today's closed worker: no network, the
    /// base file tools, workspace-write (cwd only). This is what an unspecified
    /// grant resolves to, so every pre-grant dispatch path stays byte-for-byte
    /// identical.
    pub fn minimal() -> Self {
        Self {
            network: NetworkGrant::None,
            tools: base_tools_vec(),
            fs: FsGrant::default(),
            // #1976: no per-path fence — the binary fs scope governs writes.
            write_paths: None,
            create_only: false,
            cargo_registry_credentials: false,
        }
    }

    /// #1976 — whether this grant carries a per-path write fence.
    /// `Some(_)` (even the empty read-only list) is a fence; `None` is the
    /// pre-#1976 binary behaviour.
    pub fn has_write_fence(&self) -> bool {
        self.write_paths.is_some()
    }

    /// The granted tool names, deduplicated + sorted — the closed-worker audit
    /// key. The built registry's `tool_names()` must equal this exactly ("what
    /// the operator granted, nothing more"). Dedup matches the registry, which
    /// keys tools by name, so a grant that repeats a name still audits cleanly.
    pub fn sorted_tools(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.clone();
        names.sort();
        names.dedup();
        names
    }

    /// Reject a grant the host cannot honor:
    /// - a tool outside [`GRANTABLE_TOOLS`] (the host cannot build it),
    /// - a web tool under [`NetworkGrant::None`] (a network tool with no
    ///   network is incoherent — grant `Hosts`/`Full` or drop the tool), and
    /// - an EMPTY [`NetworkGrant::Hosts`] allowlist (an operator that lists no
    ///   hosts means [`NetworkGrant::None`]; accepting it would be a fail-OPEN
    ///   trap — an empty allowlist must never read as "unrestricted").
    ///
    /// Called at parse time (the master's `goal_plan`) AND defensively at
    /// registry-build time, so an incoherent grant can never reach a live
    /// worker.
    pub fn validate(&self) -> Result<(), GrantError> {
        if let NetworkGrant::Hosts(hosts) = &self.network {
            if hosts.iter().all(|h| h.trim().is_empty()) {
                return Err(GrantError::EmptyHostAllowlist);
            }
        }
        for tool in &self.tools {
            if !GRANTABLE_TOOLS.contains(&tool.as_str()) {
                return Err(GrantError::UnknownTool(tool.clone()));
            }
        }
        if !self.network.permits_web_tools() {
            for tool in &self.tools {
                if WEB_TOOLS.contains(&tool.as_str()) {
                    return Err(GrantError::WebToolWithoutNetwork(tool.clone()));
                }
            }
        }
        if self.cargo_registry_credentials && !self.tools.iter().any(|tool| tool == "cargo_fetch") {
            return Err(GrantError::CargoCredentialsWithoutTool);
        }
        // #1976 — per-path write fence coherence:
        // - a fence under `fs: Host` is incoherent (Host lets the shell reach
        //   everything the fence forbids; deny-wins → reject),
        // - `create_only` without a fence has nothing to apply to,
        // - `create_only` over an EMPTY allowlist grants the ability to
        //   create nothing (issue: "empty list-with-create_only"),
        // - every pattern must pass the v1 syntax (see
        //   [`validate_write_path_pattern`]).
        match &self.write_paths {
            Some(paths) => {
                if self.fs.is_host() {
                    return Err(GrantError::WritePathsWithHostFs);
                }
                let all_blank = paths.iter().all(|p| p.trim().is_empty());
                if self.create_only && all_blank {
                    return Err(GrantError::EmptyWritePathsWithCreateOnly);
                }
                // An empty list without create_only is a valid read-only
                // fence; blank ENTRIES in a non-empty list are still invalid
                // patterns (caught below).
                for pattern in paths {
                    validate_write_path_pattern(pattern)?;
                }
            }
            None => {
                if self.create_only {
                    return Err(GrantError::CreateOnlyWithoutWritePaths);
                }
            }
        }
        Ok(())
    }
}

/// #1976 — validate ONE `fs.write` allowlist pattern against the v1 syntax:
/// a workspace-RELATIVE `/`-separated path whose segments may use `*` / `?`
/// wildcards. Rejects anything that could escape the workspace (`..`,
/// absolute), inject into a sandbox profile (SBPL metacharacters, control
/// bytes, `:` — the Docker mount-spec separator / Windows drive marker), or
/// silently mean different things to the tool-layer matcher vs the sandbox
/// regex translation (`**`, `[...]`, `{...}` are v1-unsupported for exactly
/// that reason — the two layers must be provably aligned).
pub fn validate_write_path_pattern(pattern: &str) -> Result<(), GrantError> {
    let reject = |reason: &'static str| {
        Err(GrantError::InvalidWritePath {
            pattern: pattern.to_owned(),
            reason,
        })
    };
    if pattern.trim().is_empty() {
        return reject("pattern is empty");
    }
    if pattern.starts_with('/') {
        return reject("pattern must be workspace-relative, not absolute");
    }
    for byte in pattern.bytes() {
        if byte < 0x20 || byte == 0x7F {
            return reject("pattern contains control characters");
        }
    }
    for ch in ['(', ')', '\\', '"'] {
        if pattern.contains(ch) {
            return reject("pattern contains sandbox-profile metacharacters ( ) \\ \"");
        }
    }
    if pattern.contains(':') {
        return reject("pattern must not contain `:` (mount-spec / drive separator)");
    }
    for ch in ['[', ']', '{', '}'] {
        if pattern.contains(ch) {
            return reject(
                "glob classes/alternations are not supported in fs.write v1 (use * and ?)",
            );
        }
    }
    if pattern.contains("**") {
        return reject("recursive `**` globs are not supported in fs.write v1");
    }
    for segment in pattern.split('/') {
        match segment {
            "" => return reject("empty path segment (`//` or trailing `/`)"),
            "." | ".." => {
                return reject(
                    "`.` / `..` path segments are not allowed (write the plain relative path)",
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// A typed rejection of an incoherent [`WorkerGrant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantError {
    /// A granted tool is not in [`GRANTABLE_TOOLS`].
    UnknownTool(String),
    /// A web tool was granted under [`NetworkGrant::None`].
    WebToolWithoutNetwork(String),
    /// Host Cargo credentials were granted without the tool that uses them.
    CargoCredentialsWithoutTool,
    /// A [`NetworkGrant::Hosts`] grant with an empty allowlist (fail-open trap).
    EmptyHostAllowlist,
    /// #1976 — a per-path write fence combined with `fs: Host` (incoherent:
    /// Host lets the shell reach everything the fence forbids).
    WritePathsWithHostFs,
    /// #1976 — `create_only` with no `write_paths` allowlist to apply to.
    CreateOnlyWithoutWritePaths,
    /// #1976 — `create_only` over an EMPTY allowlist (nothing creatable).
    EmptyWritePathsWithCreateOnly,
    /// #1976 — an `fs.write` pattern outside the v1 syntax (absolute, `..`,
    /// `**`, glob classes, profile metacharacters, ...).
    InvalidWritePath {
        pattern: String,
        reason: &'static str,
    },
}

impl std::fmt::Display for GrantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrantError::UnknownTool(tool) => write!(
                f,
                "tool `{tool}` is not grantable (must be one of: {})",
                GRANTABLE_TOOLS.join(", ")
            ),
            GrantError::WebToolWithoutNetwork(tool) => write!(
                f,
                "tool `{tool}` needs a network grant — set network to `hosts` (allowlist) \
                 or `full`, or drop the tool"
            ),
            GrantError::CargoCredentialsWithoutTool => write!(
                f,
                "cargo_registry_credentials requires the `cargo_fetch` tool grant"
            ),
            GrantError::EmptyHostAllowlist => write!(
                f,
                "network mode `hosts` needs a non-empty allowlist — an empty list denies \
                 everything; use `none` for no network"
            ),
            GrantError::WritePathsWithHostFs => write!(
                f,
                "fs.write per-path grants require the workspace fs scope — `host` grants \
                 full filesystem write, which contradicts a narrow write allowlist"
            ),
            GrantError::CreateOnlyWithoutWritePaths => write!(
                f,
                "fs.create_only requires an fs.write allowlist to apply to"
            ),
            GrantError::EmptyWritePathsWithCreateOnly => write!(
                f,
                "fs.create_only over an empty fs.write allowlist grants the ability to \
                 create nothing — list the creatable paths or drop create_only"
            ),
            GrantError::InvalidWritePath { pattern, reason } => write!(
                f,
                "fs.write pattern `{pattern}` is invalid: {reason} (v1 patterns are \
                 workspace-relative paths with `*` / `?` wildcards)"
            ),
        }
    }
}

impl std::error::Error for GrantError {}

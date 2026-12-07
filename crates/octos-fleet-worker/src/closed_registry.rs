//! Module 1 — the operator-granted, replay-safe worker tool registry (**the
//! crux**).
//!
//! PR A: a fleet task-worker no longer holds a HARDCODED closed set. The master
//! provisions each worker's capabilities explicitly at dispatch as a
//! [`WorkerGrant`] — network, tools, filesystem — and the host builds the
//! worker FROM that grant. The DEFAULT is least privilege:
//! [`WorkerGrant::minimal`] is byte-for-byte the old closed worker (no network,
//! the base seven file tools, workspace-write), so every pre-grant dispatch
//! path is unchanged.
//!
//! A worker is still *provably* bounded to exactly what it was granted:
//! [`build_fleet_worker_registry`] starts from an EMPTY [`ToolRegistry`] (never
//! [`ToolRegistry::with_builtins`], which registers ~35 tools including the
//! parking + fan-out set), registers exactly the granted tools from a KNOWN
//! CATALOG, and then hard-removes anything else with
//! [`ToolRegistry::apply_policy`]. The exhaustive audit test asserts
//! `tool_names() == grant.sorted_tools()`, so the closed-worker guarantee now
//! reads "exactly what the operator granted, nothing more" — any future dynamic
//! (MCP/plugin/skill) tool sneaking in fails the build.

use std::path::Path;
use std::sync::Arc;

use eyre::{Result, eyre};
use octos_agent::policy::{ApprovalPolicy, EffectivePermissions, FilesystemScope};
use octos_agent::sandbox::Sandbox;
use octos_agent::tools::policy::ToolPolicy;
use octos_agent::tools::write_grant::{WriteGrantViolationSink, WritePathGrant};
use octos_agent::tools::{
    CargoFetchTool, EditFileTool, GlobTool, GrepTool, ListDirTool, ReadFileTool, ShellTool,
    ToolRegistry, WebFetchTool, WebSearchTool, WriteFileTool,
};
use octos_fleet::WorkerGrant;

use crate::escalate::{EscalateTool, EscalationSlot};

/// The base tool set a *minimal* (least-privilege) worker holds — today's
/// closed seven. Kept as a named constant for docs / discriminator tests;
/// equals [`octos_fleet::BASE_TOOLS`] and `WorkerGrant::minimal().tools`. The
/// audit no longer compares against this fixed set — it compares against the
/// per-worker `grant.sorted_tools()`.
pub const ALLOWED: &[&str] = octos_fleet::BASE_TOOLS;

/// Map a [`WorkerGrant`]'s filesystem grant onto [`EffectivePermissions`].
///
/// [`FsGrant::Workspace`] (the minimal default) maps to
/// `FilesystemScope::Workspace` with `ReadWrite`, reproducing today's
/// `workspace_write()` closed worker exactly (cwd-only). [`FsGrant::Host`] maps
/// to `FilesystemScope::Host` (full daemon-user read+write) — an explicit,
/// broad operator grant.
///
/// **v1 limitation (coarse fs scope, honestly binary).** The native file tools'
/// scope IS binary (`Workspace | Host`) with no per-path allowlist, so the grant
/// is binary too — there is no silent "some paths" middle ground that would
/// promise narrow access but deliver host-wide. A narrow per-path FS grant is a
/// FOLLOW-UP (it needs a native-tool path-allowlist model), exactly like
/// per-host filtering of raw network needs an egress proxy.
///
/// [`FsGrant::Workspace`]: octos_fleet::FsGrant::Workspace
/// [`FsGrant::Host`]: octos_fleet::FsGrant::Host
fn perms_from_grant(grant: &WorkerGrant) -> EffectivePermissions {
    let mut perms =
        EffectivePermissions::workspace_write().with_approval_policy(ApprovalPolicy::Never);
    perms.filesystem_scope = filesystem_scope_of(grant);
    perms
}

/// The reach `grant` gives the worker's file tools: its working directory, or
/// the host. The one mapping, shared by the tools and by whatever reads on the
/// worker's behalf (its declared task inputs), so the two cannot disagree.
pub(crate) fn filesystem_scope_of(grant: &WorkerGrant) -> FilesystemScope {
    if grant.fs.is_host() {
        FilesystemScope::Host
    } else {
        FilesystemScope::Workspace
    }
}

/// Build the replay-safe tool registry for a fleet task-worker rooted at `cwd`,
/// FROM the operator's [`WorkerGrant`], with `sandbox` backing the shell tool
/// and each shell command's effective timeout CAPPED at `max_shell_timeout_secs`
/// (the attempt deadline, in whole seconds) so no foreground command outlives
/// it.
///
/// The registry holds EXACTLY the granted tools — the base file tools (scoped
/// by `grant.fs`) plus, if granted, the network content tools (`web_fetch` /
/// `web_search`). A tool outside the grantable catalog, or a web tool with no
/// network grant, is a hard error (`grant.validate()`), so an incoherent grant
/// can never produce a live worker.
///
/// The granted tool set is a DENYLIST at the tool boundary (it omits
/// parking/fan-out/etc.), NOT a network or process boundary. Under a `None` /
/// `Hosts` grant the surviving `shell` has NO network (the sandbox blocks raw
/// egress; the ONLY network path is the granted web tools, restricted to the
/// allowlist). Under a `Full` grant the shell reaches the network and can
/// detach children via shell-internal backgrounding that string inspection
/// cannot catch — both bounded by the **sandbox**. Passing a no-op sandbox here
/// is an operator error (flagged with a `tracing::warn!`), analogous to
/// `--danger-full-access`.
pub fn build_fleet_worker_registry(
    cwd: &Path,
    sandbox: Arc<dyn Sandbox>,
    max_shell_timeout_secs: u64,
    grant: &WorkerGrant,
    escalation: EscalationSlot,
    // #1976 — optional `[denied]`-violation audit sink. `Some` on the AGENT
    // path (the fleet host wires it to the goal ledger); `None` on the
    // acceptance-validator path (validators never call file tools) and in the
    // pure unit tests. The tool refusal is returned to the model regardless;
    // the sink is the DURABLE audit trail on top of it.
    violation_sink: Option<WriteGrantViolationSink>,
) -> Result<ToolRegistry> {
    // Reject an incoherent grant up front (unknown tool / web tool with no
    // network, or an incoherent per-path write fence — #1976) — validated at
    // parse time too, so this is defense-in-depth: an unknown tool or an
    // inexpressible fence can never reach a live worker.
    grant
        .validate()
        .map_err(|e| eyre!("fleet worker: invalid grant: {e}"))?;

    // #1976 — build the per-path write fence from the grant's `write_paths`
    // (`None` = no fence, byte-for-byte the pre-#1976 worker). Compiled ONCE
    // here and cloned onto write_file + edit_file so both enforce the same
    // allowlist. A pattern the fleet-side `validate()` already accepted must
    // compile here too; a mismatch fails the build (fail closed) rather than
    // silently dropping the fence.
    let write_fence: Option<WritePathGrant> = match &grant.write_paths {
        Some(paths) => {
            let mut fence = WritePathGrant::new(paths, grant.create_only)
                .map_err(|e| eyre!("fleet worker: invalid write grant: {e}"))?;
            if let Some(sink) = violation_sink.clone() {
                fence = fence.with_violation_sink(sink);
            }
            Some(fence)
        }
        None => None,
    };

    // P1-3-enforce (document, don't type-enforce): the API cannot police
    // sandbox quality, but a no-op sandbox leaves the shell's network reach and
    // detached children unbounded — surface it so it can't pass silently.
    if sandbox.is_noop() {
        tracing::warn!(
            "fleet worker: building a granted registry with a NO-OP sandbox — the \
             shell's network reach and detached children are UNBOUNDED; production \
             must supply a network-isolated sandbox",
        );
    }

    // Filesystem reach from the grant. Approvals FAIL CLOSED at the tool
    // boundary: a shell command the SafePolicy would ask about is denied
    // outright (a closed worker has no human to ask). `SafePolicy` is preserved
    // — we do NOT widen to AllowAll — so dangerous commands stay blocked.
    let perms = perms_from_grant(grant);
    let scope = perms.filesystem_scope; // Workspace (minimal) or Host (fs=Host)
    let access = perms.file_access; // ReadWrite

    let mut r = ToolRegistry::new();
    // Mirror `with_builtins`: record the workspace root so the agent's
    // session-scope fallback and any project-root machinery resolve against
    // the same cwd the tools are bound to.
    r.set_workspace_root(cwd.to_path_buf());

    // Build each granted tool from the KNOWN CATALOG. An unknown name is
    // unreachable after `validate()` above, but the arm returns a hard error
    // defensively rather than silently dropping a tool.
    for name in &grant.tools {
        match name.as_str() {
            "shell" => r.register(
                ShellTool::new(cwd)
                    .with_shared_sandbox(sandbox.clone())
                    .with_policy(perms.shell_command_policy())
                    .with_approval_policy(ApprovalPolicy::Never)
                    // Refuse the string-detectable detach vectors (`background:
                    // true` and a trailing `&`) as defense-in-depth — the
                    // sandbox is the real boundary for detached children.
                    .with_background_allowed(false)
                    // Hard per-command CEILING at the attempt deadline: combined
                    // with `background_allowed(false)`, no single foreground
                    // command outlives the deadline even if the LLM requests a
                    // larger `timeout_secs`.
                    .with_max_timeout_secs(max_shell_timeout_secs),
            ),
            "read_file" => r.register(ReadFileTool::new(cwd).with_filesystem_scope(scope)),
            // #1976 — write_file / edit_file carry the per-path write fence
            // when granted (deny-wins on top of the fs scope). Under
            // `create_only` write_file opens `O_CREAT|O_EXCL` and edit_file
            // is refused outright — enforced inside the tools.
            "write_file" => {
                let mut tool = WriteFileTool::new(cwd)
                    .with_filesystem_scope(scope)
                    .with_file_access(access);
                if let Some(fence) = &write_fence {
                    tool = tool.with_write_grant(fence.clone());
                }
                r.register(tool);
            }
            "edit_file" => {
                let mut tool = EditFileTool::new(cwd)
                    .with_filesystem_scope(scope)
                    .with_file_access(access);
                if let Some(fence) = &write_fence {
                    tool = tool.with_write_grant(fence.clone());
                }
                r.register(tool);
            }
            "glob" => r.register(GlobTool::new(cwd).with_filesystem_scope(scope)),
            "grep" => r.register(GrepTool::new(cwd).with_filesystem_scope(scope)),
            "list_dir" => r.register(ListDirTool::new(cwd).with_filesystem_scope(scope)),
            "cargo_fetch" => {
                let mut tool = match grant.network.web_allowlist() {
                    Some(hosts) => CargoFetchTool::new(cwd).with_host_allowlist(hosts.to_vec()),
                    None => CargoFetchTool::new(cwd),
                }
                .with_filesystem_scope(scope)
                .with_file_access(access)
                .with_registry_credentials(grant.cargo_registry_credentials);
                if let Some(fence) = &write_fence {
                    tool = tool.with_write_grant(fence.clone());
                }
                r.register(tool);
            }
            // The network content tools — buildable ONLY under a network grant
            // (`validate()` rejects them under `None`). `web_fetch` ENFORCES the
            // per-host allowlist (`Hosts` → the list; `Full` → unrestricted, the
            // private-IP block still applies). These tools are the ONLY network
            // paths under `Hosts` (the shell has no raw egress there).
            "web_fetch" => {
                let tool = match grant.network.web_allowlist() {
                    Some(hosts) => WebFetchTool::new().with_host_allowlist(hosts.to_vec()),
                    None => WebFetchTool::new(),
                };
                r.register(tool);
            }
            // `web_search` targets fixed search-PROVIDER endpoints (not arbitrary
            // content hosts), so it is catalog-gated (buildable only when
            // granted) but not itself host-allowlist-filtered in v1 — content
            // retrieval remains allowlist-bound via `web_fetch` (documented v1
            // limitation).
            "web_search" => r.register(WebSearchTool::new()),
            other => {
                return Err(eyre!(
                    "fleet worker: tool `{other}` is not in the grantable catalog"
                ));
            }
        }
    }

    // PR B — the always-on `escalate` safety valve. Registered UNCONDITIONALLY,
    // AFTER the grant loop, and NOT grant-gated: even a minimal-grant worker must
    // be able to ASK for more capability when a task hits the edge of its grant.
    // It only RECORDS a request (into the shared slot) and returns — it never
    // parks (`blocks_on_human_input == false`) and never self-widens the grant
    // (only the keeper's `goal_grant` mutates `PlanTask.grant`).
    r.register(EscalateTool::new(escalation));

    // Belt-and-suspenders: hard-remove anything not in the granted allow-set
    // PLUS the always-on `escalate` valve. A no-op today (we registered exactly
    // the grant + escalate and nothing auto-swaps), but it locks the invariant so
    // a future edit that registers an extra tool cannot silently widen the
    // worker's reach — `apply_policy` -> `retain` is a real removal. The allow
    // list is never empty here (it always contains `escalate`), so it can never
    // collapse into the empty=allow-all case.
    let mut allow = grant.tools.clone();
    allow.push("escalate".to_string());
    r.apply_policy(&ToolPolicy {
        allow,
        ..Default::default()
    });
    Ok(r)
}

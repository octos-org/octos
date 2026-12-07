//! Verified tool effects for explicitly managed workspaces.
use super::managed_file::ManagedFile;
use super::{
    ReadFileTool, TOOL_APPROVAL_CTX, Tool, ToolApprovalDecision, ToolApprovalRequest, WriteFileTool,
};
use eyre::{Result, ensure};
use octos_core::resource_rules::{Decision, Operation, ResourceRule, Selector};
use octos_store::resource_rules::Policy;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// The server resolves the workspace and its current owner before returning a policy.
pub type LoadPolicy = Arc<dyn Fn(&Path) -> Result<Option<(String, Policy)>> + Send + Sync>;

pub(super) struct Approval {
    lookup: LoadPolicy,
    root: PathBuf,
    workspace: String,
    revision: u64,
    scope: ResourceRule,
    file: Option<ManagedFile>,
}

tokio::task_local! { pub(super) static APPROVAL: Arc<Approval>; }

impl Approval {
    pub fn file_at(&self, path: &Path) -> Result<&ManagedFile> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| eyre::eyre!("expected a file approval"))?;
        ensure!(
            path == self.root.join(&file.relative),
            "file differs from approved path"
        );
        self.check(&self.scope.selector)?;
        Ok(file)
    }

    pub fn check_url(&self, url: &url::Url) -> Result<()> {
        self.check(&domain(url)?)
    }

    /// The workspace the approved command must run in.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Re-verify a managed argv against the approved selector and the live
    /// policy. The executor never joins argv back into a shell string.
    pub fn check_command(&self, argv: &[String]) -> Result<()> {
        let actual = Selector::Command {
            program: argv
                .first()
                .ok_or_else(|| eyre::eyre!("empty argv"))?
                .into(),
            argv_prefix: argv.to_vec(),
        };
        ensure!(
            matches!(&self.scope.selector, Selector::Command { .. })
                && self.scope.selector.contains(&actual),
            "command differs from the approved invocation"
        );
        self.check(&actual)
    }

    fn check(&self, actual: &Selector) -> Result<()> {
        let (key, policy) =
            (self.lookup)(&self.root)?.ok_or_else(|| eyre::eyre!("workspace policy changed"))?;
        ensure!(
            policy.managed && key == self.workspace,
            "workspace policy changed"
        );
        let already_approved = self.scope.selector == *actual && policy.revision == self.revision;
        ensure!(
            already_approved
                || policy.matching_decision(self.scope.operation, actual) == Some(Decision::Allow),
            "resource requires a new approval"
        );
        Ok(())
    }
}

/// Split a managed command line into argv WITHOUT shell evaluation. Quotes
/// and escapes are honoured, but operators, substitution, globs and control
/// characters refuse the whole command: a managed executor must not widen a
/// saved argv prefix into arbitrary shell behaviour.
pub(super) fn parse_managed_argv(command: &str) -> Result<Vec<String>> {
    let argv = shlex::split(command)
        .ok_or_else(|| eyre::eyre!("managed commands require balanced quotes"))?;
    ensure!(!argv.is_empty(), "managed commands require a program");
    ensure!(
        !argv[0].starts_with('-') && !argv[0].is_empty(),
        "managed commands require a program, not a flag"
    );
    // Any operator metachar anywhere — shlex only detaches operators in some
    // positions ("status;rm" splits into "status;rm", one word), so a whole-
    // token check would miss redirection and chains glued to arguments.
    for token in &argv {
        ensure!(
            !token.contains(['|', '&', ';', '>', '<', '$', '`', '*', '?', '~'])
                && !token.chars().any(char::is_control),
            "managed commands refuse shell operators, substitution, globs, and control characters"
        );
    }
    Ok(argv)
}

fn domain(url: &url::Url) -> Result<Selector> {
    let Some(url::Host::Domain(host)) = url.host() else {
        eyre::bail!("expected an HTTPS hostname")
    };
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "expected HTTPS without embedded credentials"
    );
    Ok(Selector::Domain {
        host: host.trim_end_matches('.').into(),
        port: url
            .port_or_known_default()
            .ok_or_else(|| eyre::eyre!("missing port"))?,
        direct_subdomains: false,
    })
}

/// N180: execute an approved argv directly — no shell — when a managed
/// approval is in scope. `None` leaves the caller on its normal path.
pub(super) async fn run_if_managed(
    ctx: &super::ToolContext,
    command: &str,
    name: &str,
) -> Result<Option<super::ToolResult>> {
    if APPROVAL.try_with(|_| ()).is_err() {
        return Ok(None);
    }
    let argv = parse_managed_argv(command)?;
    let root = APPROVAL.with(|approval| {
        approval
            .check_command(&argv)
            .map(|_| approval.root().to_path_buf())
    })?;
    const MANAGED_MAX: std::time::Duration = std::time::Duration::from_secs(120);
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(&root);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    crate::subprocess_env::sanitize_command_env(
        &mut cmd,
        &crate::subprocess_env::EnvAllowlist::empty(),
    );
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ok(Some(super::ToolResult::fail(format!(
                "Managed command failed to start: {e}"
            ))));
        }
    };
    let pid = child.id();
    const PIPE_CAP: usize = 64 * 1024;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let wait = async {
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (out_r, err_r, status) = tokio::join!(
            tokio::io::copy(&mut out, &mut stdout),
            tokio::io::copy(&mut err, &mut stderr),
            child.wait()
        );
        out_r?;
        err_r?;
        stdout.truncate(PIPE_CAP);
        stderr.truncate(PIPE_CAP);
        status
    };
    let outcome = tokio::select! {
        r = tokio::time::timeout(MANAGED_MAX, wait) => Some(r),
        _ = async {
            if let Some(token) = ctx.turn_cancel.clone() {
                token.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => None,
    };
    let Some(outcome) = outcome else {
        super::shell::terminate_process_tree(pid).await;
        return Ok(Some(super::ToolResult::fail(format!(
            "Managed command cancelled by turn interrupt: {command}"
        ))));
    };
    let status = match outcome {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            return Ok(Some(super::ToolResult::fail(format!(
                "Managed command failed: {e}"
            ))));
        }
        Err(_) => {
            super::shell::terminate_process_tree(pid).await;
            return Ok(Some(super::ToolResult::fail(format!(
                "Managed command timed out after {}s: {command}",
                MANAGED_MAX.as_secs()
            ))));
        }
    };
    let exit_code = status.code().unwrap_or(-1);
    let mut text = String::from_utf8_lossy(&stdout).into_owned();
    if !stderr.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n--- stderr ---\n");
        }
        text.push_str(&String::from_utf8_lossy(&stderr));
    }
    let suffix = format!("\n\nExit code: {exit_code}");
    let max_output = octos_core::tool_output_limit(name);
    octos_core::truncate_utf8(
        &mut text,
        max_output - suffix.len(),
        "\n... (output truncated)",
    );
    text.push_str(&suffix);
    Ok(Some(super::ToolResult {
        output: text,
        success: status.success(),
        ..Default::default()
    }))
}

pub(super) async fn authorize<'a>(
    lookup: Option<&LoadPolicy>,
    root: Option<&Path>,
    ctx: &super::ToolContext,
    tool: &'a dyn Tool,
    builtin: bool,
    args: &serde_json::Value,
) -> Result<Option<(&'a dyn Tool, Arc<Approval>)>> {
    let Some(lookup) = lookup else {
        return Ok(None);
    };
    let root = root.ok_or_else(|| eyre::eyre!("workspace binding unavailable"))?;
    let Some((workspace, policy)) = lookup(root)? else {
        return Ok(None);
    };
    if !policy.managed {
        return Ok(None);
    }
    ensure!(
        builtin,
        "managed workspace requires a verified built-in tool"
    );
    ensure!(
        ctx.session_scope
            .as_ref()
            .is_some_and(|scope| scope.workspace() == root),
        "call does not belong to this workspace"
    );
    let (native, operation, selector, label, file): (&dyn Tool, _, _, _, _) =
        if let Some(fetch) = tool.as_any().downcast_ref::<super::WebFetchTool>() {
            ensure!(
                args.get("requests").is_none(),
                "managed fetch requires a single URL"
            );
            let url = url::Url::parse(
                args["url"]
                    .as_str()
                    .ok_or_else(|| eyre::eyre!("missing URL"))?,
            )?;
            (
                fetch,
                Operation::Read,
                domain(&url)?,
                url.origin().ascii_serialization(),
                None,
            )
        } else if let Some(native) = tool
            .as_any()
            .downcast_ref::<super::ExecCommandTool>()
            .map(|t| t as &dyn Tool)
            .or_else(|| {
                tool.as_any()
                    .downcast_ref::<super::coding_tools::BashTool>()
                    .map(|t| t as &dyn Tool)
            })
        {
            // N180: structured argv only. The prefix rule must match the exact
            // argv; anything the tokenizer refuses keeps the existing path
            // (managed workspaces bail below, unmanaged never reach here).
            ensure!(
                !args
                    .get("background")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                "managed commands run in the foreground"
            );
            let command = args
                .get("cmd")
                .or_else(|| args.get("command"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| eyre::eyre!("managed commands require a command string"))?;
            let argv = parse_managed_argv(command)?;
            let selector = Selector::Command {
                program: argv[0].clone().into(),
                argv_prefix: argv.clone(),
            };
            (native, Operation::Execute, selector, argv.join(" "), None)
        } else {
            let (operation, native): (_, &dyn Tool) =
                if let Some(read) = tool.as_any().downcast_ref::<ReadFileTool>() {
                    (Operation::Read, read)
                } else if let Some(write) = tool.as_any().downcast_ref::<WriteFileTool>() {
                    (Operation::Write, write)
                } else {
                    eyre::bail!("this tool has no verified resource in managed mode");
                };
            ensure!(
                args.get("files").is_none(),
                "managed file calls require one verified target"
            );
            let value = args
                .get("path")
                .or_else(|| args.get("filePath"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| eyre::eyre!("missing file path"))?;
            let path = Path::new(value);
            let relative = if path.is_absolute() {
                path.strip_prefix(root)?
            } else {
                path
            };
            if operation == Operation::Write {
                ensure!(
                    ctx.effective_permissions
                        .as_ref()
                        .is_some_and(|p| p.file_access.allows_write()),
                    "file writing is not permitted"
                );
            }
            let resolved = match (operation, ctx.session_scope.as_ref()) {
                (Operation::Read, Some(scope)) => {
                    super::resolve_path_for_session_scope_read(scope, value)
                }
                (Operation::Write, Some(scope)) => {
                    super::resolve_path_for_session_scope_write(scope, value)
                }
                _ => eyre::bail!("managed tool requires an opened workspace scope"),
            }
            .map_err(eyre::Report::msg)?;
            ensure!(
                resolved == root.join(relative),
                "file is outside its verified resource scope"
            );
            let file = ManagedFile::bind(root, relative, operation)?;
            let (_, selector) = file.effect();
            (
                native,
                operation,
                selector,
                relative.display().to_string(),
                Some(file),
            )
        };
    let scope = ResourceRule {
        operation,
        selector,
        decision: Decision::Allow,
    };
    let name = native.name();
    let default = if operation == Operation::Read {
        Decision::Allow
    } else {
        Decision::Ask
    };
    let decision = policy
        .matching_decision(operation, &scope.selector)
        .unwrap_or(default);
    match decision {
        Decision::Deny => eyre::bail!("workspace rule denies this operation"),
        Decision::Ask => {
            ensure!(
                ctx.effective_permissions
                    .as_ref()
                    .is_some_and(|p| p.approval_policy.allows_prompt()),
                "interactive approvals are disabled"
            );
            let requester = TOOL_APPROVAL_CTX
                .try_with(Arc::clone)
                .map_err(|_| eyre::eyre!("operation requires an interactive approval"))?;
            let request = ToolApprovalRequest {
                tool_id: name.into(),
                tool_name: name.into(),
                title: format!("Approve {name}?"),
                body: format!("{operation:?} {label}"),
                command: None,
                cwd: Some(root.display().to_string()),
                once_only: true,
                host_tool: None,
            };
            ensure!(
                requester
                    .request_resource_approval(request, &workspace, &scope)
                    .await
                    == ToolApprovalDecision::Approve,
                "workspace resource approval denied"
            );
        }
        Decision::Allow => {}
    }
    let approval = Approval {
        lookup: lookup.clone(),
        root: root.into(),
        workspace,
        revision: policy.revision,
        scope,
        file,
    };
    Ok(Some((native, Arc::new(approval))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octos_store::resource_rules::{Entry, Policy, Source};

    fn argv(cmd: &str) -> Vec<String> {
        parse_managed_argv(cmd).unwrap()
    }
    fn status_rule() -> ResourceRule {
        ResourceRule {
            operation: Operation::Execute,
            selector: Selector::Command {
                program: "git".into(),
                argv_prefix: vec!["git".into(), "status".into()],
            },
            decision: Decision::Allow,
        }
    }
    fn approval(root: &std::path::Path) -> Arc<Approval> {
        let mut policy = Policy {
            managed: true,
            ..Policy::default()
        };
        policy.rules.insert(
            uuid::Uuid::nil(),
            Entry {
                rule: status_rule(),
                revision: 0,
                source: Source::Settings,
            },
        );
        Arc::new(Approval {
            lookup: Arc::new(move |_| {
                Ok(Some((
                    "ws".into(),
                    serde_json::from_slice(&serde_json::to_vec(&policy).unwrap()).unwrap(),
                )))
            }),
            root: root.into(),
            workspace: "ws".into(),
            revision: 0,
            scope: status_rule(),
            file: None,
        })
    }

    #[test]
    fn managed_argv_is_structured_and_refuses_shell_widening() {
        assert_eq!(argv("git status"), ["git", "status"]);
        assert_eq!(argv("pnpm test 'a b'"), ["pnpm", "test", "a b"]);
        for cmd in [
            "git status | cat",
            "git status; rm -f x",
            "git push --force &",
            "echo $(id)",
            "echo `id`",
            "ls *.rs",
            "cat f?ile",
            "cd ~",
            "echo $HOME",
            "git status > out",
            "echo 'unterminated",
            "",
            "-x y",
        ] {
            assert!(parse_managed_argv(cmd).is_err(), "must refuse: {cmd}");
        }
    }

    #[tokio::test]
    async fn prefix_rule_governs_real_execution() {
        let tmp = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        let ctx = crate::tools::ToolContext::zero();
        let approval = approval(tmp.path());
        let result = APPROVAL
            .scope(
                approval.clone(),
                run_if_managed(&ctx, "git status --short --branch", "exec_command"),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(
            result.success
                && result.output.contains("main")
                && result.output.contains("Exit code: 0"),
            "output: {}",
            result.output
        );
        assert!(approval.check_command(&argv("git status")).is_ok());
        assert!(
            approval.check_command(&argv("git push")).is_err(),
            "unapproved argv must not execute"
        );
        let denied = APPROVAL
            .scope(approval, run_if_managed(&ctx, "git push", "exec_command"))
            .await;
        assert!(denied.is_err(), "unapproved argv must not execute");
    }
}

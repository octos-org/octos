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

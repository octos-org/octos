//! Coordinator entry for image-to-editable PowerPoint. The existing scheduler
//! owns worker turns and the existing PPTX runtime owns the page gates.
use super::*;
use eyre::{Context as _, ContextCompat as _, ensure};
use octos_agent::tools::{Tool, ToolContext, ToolResult};
use octos_workflows::plan_admission::PlanAdmission;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Page {
    id: String,
    reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inputs: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    pages: Vec<Page>,
    deliverable: String,
    #[serde(default)]
    instructions: String,
    min_score: Option<u8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    require_final_review: bool,
}

pub(super) fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["pages","deliverable"],"properties":{
        "pages":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,
            "required":["id","reference"],"properties":{"id":{"type":"string"},"reference":{"type":"string","description":"Original page image, workspace-relative."},
            "background":{"type":"string","description":"Existing text-free plate, workspace-relative."},
            "inputs":{"type":"array","items":{"type":"string"}}}}},
        "deliverable":{"type":"string","description":"Workspace-relative output PPTX path."},
        "require_final_review":{"type":"boolean","description":"Require independent review of the assembled deck and its renders in addition to page signoff."},
        "instructions":{"type":"string"},"min_score":{"type":"integer","minimum":0,"maximum":100}
    }})
}

pub(super) fn confine_page_tools(registry: &mut octos_agent::ToolRegistry) {
    let has_pptx = registry.is_tool_model_reachable("pptx_tool")
        && registry
            .get("pptx_tool")
            .and_then(|t| {
                t.as_any()
                    .downcast_ref::<octos_agent::plugins::PluginTool>()
            })
            .is_some_and(|t| t.plugin_name() == "pptx-runtime");
    let allowed: Vec<_> = [
        "read_file",
        "write_file",
        "edit_file",
        "list_dir",
        "glob",
        "grep",
    ]
    .into_iter()
    .filter(|name| registry.is_builtin_name(name) && registry.is_tool_model_reachable(name))
    .collect();
    registry.retain(|name| (name == "pptx_tool" && has_pptx) || allowed.contains(&name));
    if has_pptx {
        registry.grant_direct_surface("pptx_tool");
    }
}

#[cfg(test)]
#[test]
fn page_peer_can_submit_directly_but_cannot_launch_processes() {
    use octos_agent::{ToolRegistry, plugins::PluginTool, tools::ToolOrigin};
    let temp = tempfile::tempdir().unwrap();
    let mut tools = ToolRegistry::with_builtins(temp.path());
    let def = serde_json::from_value(json!({"name":"pptx_tool","description":"PPTX operations"}))
        .unwrap();
    let plugin = PluginTool::new("pptx-runtime".into(), def, temp.path().join("pptx-runtime"));
    tools.register_with_origin(plugin, ToolOrigin::Plugin);
    assert!(tools.get("exec_command").is_some());
    confine_page_tools(&mut tools);
    assert!(tools.is_tool_model_reachable("pptx_tool"));
    assert!(tools.is_tool_model_reachable("read_file"));
    for name in [
        "exec_command",
        "shell",
        "bash",
        "run_tool",
        "spawn",
        "peer_send_input",
        "peer_publish",
    ] {
        assert!(tools.get(name).is_none(), "{name}");
    }
}

fn relative(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(['\\', ':'])
        && Path::new(s)
            .components()
            .all(|p| matches!(p, std::path::Component::Normal(_)))
}

impl Page {
    fn inputs(&self) -> Vec<Value> {
        std::iter::once(&self.reference)
            .chain(self.background.iter())
            .chain(&self.inputs)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|p| json!({"path":p,"required":true}))
            .collect()
    }
}
impl Request {
    fn validate(&self) -> eyre::Result<()> {
        ensure!(
            relative(&self.deliverable)
                && !Path::new(&self.deliverable).starts_with(".octos")
                && self.deliverable.to_ascii_lowercase().ends_with(".pptx"),
            "deliverable must be a workspace-relative PPTX"
        );
        ensure!(
            !self.pages.is_empty() && self.min_score.is_none_or(|n| n <= 100),
            "invalid page list or score"
        );
        let mut ids = std::collections::HashSet::new();
        for p in &self.pages {
            ensure!(
                !p.id.is_empty()
                    && p.id.len() <= 64
                    && p.id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                    && ids.insert(p.id.to_ascii_lowercase()),
                "invalid or duplicate page ID"
            );
            ensure!(
                p.inputs().iter().all(|v| v["path"]
                    .as_str()
                    .is_some_and(|p| relative(p) && p != self.deliverable)),
                "all inputs must be workspace-relative"
            );
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Host {
    pub state: Arc<AppState>,
    pub ledger: Arc<UiProtocolLedger>,
    pub contracts: Arc<UiProtocolContractStores>,
    pub connection: ConnectionId,
    pub features: ConnectionUiFeatures,
    pub master: SessionKey,
    pub profile: String,
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
}

pub(super) fn run_id(master: &SessionKey, workspace: &Path) -> eyre::Result<String> {
    Ok(pptx_dispatch::digest(&serde_json::to_vec(&json!([
        "editable-pptx",
        master,
        workspace
    ]))?))
}

fn admitted(receipt: &Value) -> ToolResult {
    ToolResult {
        success: true,
        output: receipt.to_string(),
        structured_metadata: Some(json!({"workflow_acknowledgement":format!(
            "Editable PowerPoint workflow accepted for {} pages. Page production and independent review are pending.",
            receipt["pages"])})),
        ..Default::default()
    }
}

impl Host {
    async fn prepare_peer(
        &self,
        run: &str,
        page: &Page,
        role: &str,
        inputs: &[Value],
    ) -> eyre::Result<String> {
        let key = pptx_dispatch::digest(format!("{run}/{}/{role}", page.id).as_bytes());
        let slug = format!("wf-{role}-{}", &key[..24]);
        let topic = format!("peer-{slug}");
        let peer = SessionKey::with_profile_topic(
            &self.profile,
            self.master.channel(),
            self.master.chat_id(),
            &topic,
        );
        let rpc_error = |e: RpcError| eyre::eyre!("{}", e.message);
        let owner_policy =
            effective_permissions_for_session(&self.state, &self.master, Some(&self.profile))
                .await
                .map_err(rpc_error)?;
        let peer_policy =
            effective_permissions_for_session(&self.state, &peer, Some(&self.profile))
                .await
                .map_err(rpc_error)?;
        ensure!(
            owner_policy.file_access.allows_write() && owner_policy == peer_policy,
            "peer must have the coordinator's effective permissions"
        );
        let peers = self.data_dir.join("peers");
        if let Some(dir) = staged_peer_dir(&peers, &slug) {
            ensure!(
                peer_io::read_peer_file(&dir, "workflow-run", 128).as_deref() == Some(run)
                    && peer_io::read_peer_file(
                        &dir,
                        "originator",
                        peer_io::PEER_FILE_READ_CAP_SMALL
                    )
                    .as_deref()
                        == Some(&self.master.0)
                    && !peer_is_closed(&peers, &slug),
                "peer stage belongs to a different or closed run"
            );
        } else {
            let request = RpcRequest::new(
                "skill-workflow",
                "peer/prepare",
                json!({"session_id":self.master,"profile_id":self.profile,
                "cwd":self.workspace,"names":[slug],"worktree":false,"workflow_run":run,"inputs":inputs,
                "brief":format!("{} for editable slide {}. Follow the frozen page assignment.",role,page.id)}),
            );
            let staged = stage_peers_for_prepare(&self.state, None, &request, Some(&self.profile))
                .await
                .map_err(rpc_error)?;
            ensure!(
                staged["slug"] == slug && staged["topic"] == topic && staged["workflow_run"] == run,
                "peer staging receipt mismatch"
            );
        }
        let params = SessionOpenParams {
            session_id: peer.clone(),
            topic: Some(topic),
            cwd: Some(self.workspace.to_string_lossy().into_owned()),
            profile_id: Some(self.profile.clone()),
            ..Default::default()
        };
        let forwarders: SharedLiveForwarders = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        open_session_result_with_mode(
            &self.state,
            &self.ledger,
            &forwarders,
            &self.contracts.approvals,
            &self.contracts.user_questions,
            self.connection,
            Some(&self.profile),
            Some(&self.profile),
            self.features,
            params,
            false,
        )
        .await
        .map_err(rpc_error)?;
        ensure!(
            PeerCheckpointHandoff::capture(&peers, &self.profile, &peer, &self.workspace)
                .is_some_and(|s| s.master == self.master),
            "opened peer has no matching workspace binding"
        );
        Ok(peer.0)
    }

    pub(super) async fn start(
        &self,
        raw: Value,
        ctx: ToolContext,
        plugin: Arc<dyn Tool>,
    ) -> eyre::Result<ToolResult> {
        let request: Request = serde_json::from_value(raw)?;
        request.validate()?;
        let owner = ctx
            .continuation_owner
            .as_deref()
            .ok_or_else(|| eyre::eyre!("missing coordinator identity"))?;
        ensure!(
            owner.strip_prefix("session:").unwrap_or(owner) == self.master.0,
            "unexpected workflow coordinator"
        );
        let scope = ctx
            .session_scope
            .as_deref()
            .ok_or_else(|| eyre::eyre!("missing coordinator workspace scope"))?;
        ensure!(
            dunce::canonicalize(scope.workspace())? == dunce::canonicalize(&self.workspace)?,
            "workflow workspace changed"
        );
        let mut bindings = Vec::new();
        for page in &request.pages {
            let inputs =
                octos_core::task_inputs::parse_declared_inputs(Some(&json!(page.inputs())))
                    .map_err(eyre::Report::msg)?;
            let report = octos_agent::task_inputs::check_declared_inputs(
                &inputs,
                octos_agent::task_inputs::InputAuthority::Session(scope),
            );
            ensure!(
                report.undelivered_required().next().is_none(),
                "page {} inputs unavailable: {}",
                page.id,
                serde_json::to_string(&report)?
            );
            let pinned: Vec<Value> = report
                .inputs
                .into_iter()
                .filter_map(|item| {
                    if let octos_core::task_inputs::InputOutcome::Delivered { sha256, .. } =
                        item.outcome
                    {
                        Some(json!({"path":item.path,"sha256":sha256,"required":true}))
                    } else {
                        None
                    }
                })
                .collect();
            bindings.push(pinned);
        }
        let run = run_id(&self.master, &self.workspace)?;
        let dir = self.data_dir.join("skill-workflows").join(&run);
        let occurrence = run.clone();
        let frozen = json!({"request":request, "inputs":bindings});
        let mut admission =
            tokio::task::spawn_blocking(move || PlanAdmission::open(&dir, &occurrence, &frozen))
                .await??;
        if let Some(receipt) = admission.plan() {
            return Ok(admitted(receipt));
        }
        let mut rows = Vec::new();
        for (page, inputs) in request.pages.iter().zip(&bindings) {
            let maker = self.prepare_peer(&run, page, "maker", inputs).await?;
            let reviewer = self.prepare_peer(&run, page, "reviewer", inputs).await?;
            let bound_file = |path: &str| -> eyre::Result<Value> {
                let input = inputs
                    .iter()
                    .find(|v| v["path"].as_str() == Some(path))
                    .context("missing source binding")?;
                Ok(json!({"path":path,"sha256":input["sha256"]}))
            };
            let base = format!(".octos/page-work/{}/{}", &run[..16], page.id);
            let mut row = json!({"id":page.id,"reference":bound_file(&page.reference)?,"inputs":inputs,"maker_session":maker,
                "reviewer_session":reviewer,"candidate":format!("{base}/candidate.json"),"review":format!("{base}/review.json")});
            if let Some(plate) = &page.background {
                row["approved_background"] = bound_file(plate)?;
            }
            rows.push(row);
        }
        let mut plan = json!({"schema_version":2,"coordinator_session":owner,"pages":rows,"shared_brief":request.instructions,
            "min_score":request.min_score.unwrap_or(95),"rubric":{"content":20,"editability":20,"typography":20,"readability":15,"fidelity":15,"sources":10}});
        if request.require_final_review {
            plan["require_final_review"] = json!(true);
        }
        let mut prepare = json!({"action":"page_workflow_prepare","task_id":run,"stagnant_attempts":2,"deliverables":[request.deliverable],"page_plan":plan});
        if let [page] = request.pages.as_slice() {
            prepare["arbiter_agent"] = json!(
                self.prepare_peer(&run, page, "arbiter", &bindings[0])
                    .await?
            );
        }
        let prepared = plugin.execute(&prepare).await?;
        ensure!(prepared.success, "PPTX workflow setup: {}", prepared.output);
        let result: Value =
            serde_json::from_str(&prepared.output).wrap_err("invalid page assignment receipt")?;
        let digest = result["peer_send_input"]["pptx_batch"]
            .as_str()
            .ok_or_else(|| eyre::eyre!("no page dispatch batch"))?;
        let dispatch = pptx_dispatch::deliver(
            default_agent_orchestrator(),
            &self.workspace,
            &self.data_dir.join("peers"),
            &self.profile,
            &self.master,
            digest,
        )?;
        ensure!(
            dispatch["failed"] == 0,
            "page dispatch incomplete: {dispatch}"
        );
        let receipt = json!({"skill":"pptx","workflow_run":run,"status":"admitted","pages":request.pages.len(),"dispatch":dispatch,"quality_approved":false});
        admission.publish_plan(&receipt)?;
        Ok(admitted(&receipt))
    }
}

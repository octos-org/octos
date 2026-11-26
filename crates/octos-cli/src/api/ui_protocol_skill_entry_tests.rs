//! Opt-in OUP integration using the actual separately packaged PPTX executable.
use super::*;
use octos_agent::plugins::PluginLoader;

const MAKE: &str = "把 P3.png、P17.png 做成可编辑 PPTX，交付 editable.pptx";
const SINGLE: &str = "只把第 17 页做成 editable.pptx，合稿后独立复审。";
const EXPLAIN: &str = "图片转成可编辑 PPTX 时，“可编辑”是什么意思？只解释这个概念。";

#[derive(Default)]
struct EntryModel {
    requested: AtomicUsize,
    live: Option<Arc<dyn octos_llm::LlmProvider>>,
    single_reference: String,
}
/// Permit routine existence checks against the synthetic fixtures in the live
/// smoke. All other shell operations are outside the route-selection test.
fn fixture_listing(args: &Value) -> bool {
    let Some(cmd) = args["cmd"].as_str().or(args["command"].as_str()) else {
        return false;
    };
    let work = std::path::PathBuf::from(std::env::var_os("OCTOS_DATA_DIR").unwrap()).join("work");
    let inside = |p: &str| {
        let path = Path::new(p);
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            work.join(path)
        };
        path.canonicalize()
            .is_ok_and(|path| path.starts_with(&work))
    };
    if args["workdir"].as_str().is_some_and(|p| !inside(p)) {
        return false;
    }
    cmd.split("&&").all(|part| {
        let mut words = part.split_ascii_whitespace();
        matches!(words.next(), Some("ls" | "pwd" | "file"))
            && words.all(|w| {
                matches!(
                    w,
                    "-l" | "-a" | "-la" | "-al" | "-lh" | "-lah" | "-1" | "*.png" | "."
                ) || (w
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/-._".contains(&c))
                    && !w.starts_with('-')
                    && inside(w))
            })
    })
}

#[async_trait::async_trait]
impl octos_llm::LlmProvider for EntryModel {
    async fn chat(
        &self,
        messages: &[Message],
        tools: &[octos_llm::ToolSpec],
        config: &octos_llm::ChatConfig,
    ) -> eyre::Result<ChatResponse> {
        let prompt = messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::User)
            .unwrap()
            .content
            .as_str();
        let entry = tools
            .iter()
            .find(|tool| tool.name == "pptx_tool")
            .expect("first-class PPTX workflow entry");
        assert_eq!(
            entry.input_schema["properties"]["action"]["enum"],
            json!(["workflow_start"])
        );
        let mut calls = vec![];
        if let Some(provider) = &self.live {
            let round = self.requested.fetch_add(1, Ordering::SeqCst) + 1;
            eyre::ensure!(round <= 12, "bounded route-selection smoke exhausted");
            let advertised = messages
                .iter()
                .any(|m| m.content.contains("host-managed entry"));
            eprintln!("request {round}, workflow entry present at provider boundary: {advertised}");
            let response = provider.chat(messages, tools, config).await?;
            for call in &response.tool_calls {
                let (name, args) = if call.name == "run_tool" {
                    (
                        call.arguments["name"].as_str().unwrap_or_default(),
                        &call.arguments["arguments"],
                    )
                } else {
                    (call.name.as_str(), &call.arguments)
                };
                eprintln!(
                    "model route, request {round}: {name} {}",
                    args["action"].as_str().unwrap_or("")
                );
                eyre::ensure!(
                    matches!(
                        name,
                        "discover_tools"
                            | "list_skills"
                            | "read_skill"
                            | "load_skill"
                            | "read_file"
                            | "list_directory"
                            | "glob"
                            | "view_image"
                    ) || (name == "exec_command" && fixture_listing(args))
                        || (name == "pptx_tool"
                            && matches!(
                                args["action"].as_str(),
                                Some("workflow_start" | "image_info" | "help" | "doctor")
                            )),
                    "model chose another route: {name}"
                );
            }
            return Ok(response);
        }
        if prompt.contains(MAKE) || prompt.contains(SINGLE) {
            let workflow = if prompt.contains(SINGLE) {
                json!({"pages":[{"id":"P17","reference":self.single_reference}],"deliverable":"editable.pptx","require_final_review":true})
            } else {
                json!({"pages":[{"id":"P3","reference":"P3.png"},{"id":"P17","reference":"P17.png"}],"deliverable":"editable.pptx"})
            };
            self.requested.fetch_add(1, Ordering::SeqCst);
            calls.push(octos_core::ToolCall {
                id:uuid::Uuid::new_v4().to_string(),name:"run_tool".into(),
                arguments:json!({"name":"pptx_tool","arguments":{"action":"workflow_start","workflow":workflow}}),metadata:None,
            });
        }
        Ok(ChatResponse {
            content: Some("OK".into()),
            reasoning_content: None,
            stop_reason: if calls.is_empty() {
                StopReason::EndTurn
            } else {
                StopReason::ToolUse
            },
            tool_calls: calls,
            usage: Default::default(),
            provider_index: None,
        })
    }
    fn model_id(&self) -> &str {
        "skill-entry-fixture"
    }
    fn provider_name(&self) -> &str {
        "stub"
    }
}

#[test]
#[ignore = "set OCTOS_TEST_PPTX_EXECUTABLE to the release octos-pptx and run this test alone"]
fn editable_workflow_from_ordinary_turn() {
    let exe = std::env::var_os("OCTOS_TEST_PPTX_EXECUTABLE").expect("PPTX executable");
    let path = std::path::PathBuf::from(exe).canonicalize().unwrap();
    if std::env::var_os("OCTOS_WORKFLOW_TEST_CHILD").is_none() {
        for variant in if std::env::var_os("OCTOS_TEST_WORKFLOW_LIVE_PROFILE").is_some() {
            &["multi"][..]
        } else {
            &["multi", "single"][..]
        } {
            let data = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "editable_workflow_from_ordinary_turn",
                    "--ignored",
                    "--nocapture",
                ])
                .env("OCTOS_DATA_DIR", data.path())
                .env("OCTOS_WORKFLOW_TEST_CHILD", variant)
                .env("OCTOS_TEST_PPTX_EXECUTABLE", &path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap()
        .block_on(exercise_entry(path))
}

async fn exercise_entry(path: std::path::PathBuf) {
    let data = std::path::PathBuf::from(std::env::var_os("OCTOS_DATA_DIR").unwrap());
    let work = data.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = dunce::canonicalize(work).unwrap();
    for id in ["P3", "P17"] {
        std::fs::write(
            work.join(format!("{id}.png")),
            include_bytes!("../../../../book/theme/favicon.png"),
        )
        .unwrap();
    }
    let live = std::env::var("OCTOS_TEST_WORKFLOW_LIVE_PROFILE")
        .ok()
        .map(|id| {
            let registry = std::path::PathBuf::from(
                std::env::var_os("OCTOS_TEST_PROFILE_ROOT").expect("profile registry root"),
            );
            let store = crate::profiles::ProfileStore::open(&registry, &data).unwrap();
            let profile = store.resolve_runtime_profile(&store.get(&id).unwrap().expect("profile"));
            let config = crate::profiles::config_from_profile(&profile, None, None);
            assert_eq!(config.provider.as_deref(), Some("deepseek"));
            assert!(config.base_url.as_deref().is_none_or(|url| matches!(
                url.trim_end_matches('/'),
                "https://api.deepseek.com" | "https://api.deepseek.com/v1"
            )));
            crate::commands::gateway::profile_factory::build_llm_stack(&config, true, &data)
                .expect("official DeepSeek profile")
                .0
        });
    let single_reference = if let Some(jpeg) = std::env::var_os("OCTOS_TEST_PPTX_SINGLE_JPEG") {
        std::fs::copy(jpeg, work.join("P17.jpg")).unwrap();
        "P17.jpg"
    } else {
        "P17.png"
    };
    let real = live.is_some();
    let model = Arc::new(EntryModel {
        single_reference: single_reference.into(),
        live,
        ..Default::default()
    });
    let (mut state, runtime, _cleanup) =
        test_support::state_with_profile_llm(&data, MAIN_PROFILE_ID, model.clone()).await;
    drop(runtime);
    let runtime = Arc::get_mut(
        Arc::get_mut(&mut state)
            .unwrap()
            .profiles
            .get_mut(MAIN_PROFILE_ID)
            .unwrap(),
    )
    .unwrap();
    let skills = data.join("skills");
    let instructions = skills.join("pptx");
    let plugin = skills.join("pptx-runtime");
    let retired = skills.join("mofa-slides");
    for dir in [&instructions, &plugin, &retired] {
        std::fs::create_dir_all(dir).unwrap();
    }
    // Install the package using the same directory layout as an external skill.
    let skill_body = include_str!("../../../octos-agent/resource-skills/pptx/SKILL.md");
    std::fs::write(
        instructions.join("SKILL.md"),
        format!("{skill_body}\nExternal installation marker."),
    )
    .unwrap();
    let manifest = include_str!("../../../app-skills/pptx-runtime/manifest.json");
    std::fs::write(plugin.join("manifest.json"), manifest).unwrap();
    std::fs::copy(&path, plugin.join("main")).unwrap();
    std::fs::write(
        retired.join("manifest.json"),
        manifest
            .replace("pptx-runtime", "mofa-slides")
            .replace("pptx_tool", "mofa_slides"),
    )
    .unwrap();
    std::fs::write(
        retired.join("SKILL.md"),
        "---\nname: mofa-slides\ndescription: Retired slides\n---\nLegacy",
    )
    .unwrap();
    let catalog = octos_agent::SkillsLoader::new(&data);
    assert!(
        catalog
            .load_skill("pptx")
            .await
            .unwrap()
            .unwrap()
            .contains("External installation marker.")
    );
    assert!(catalog.load_skill("mofa-slides").await.unwrap().is_none());
    assert!(
        !catalog
            .list_skills()
            .await
            .unwrap()
            .iter()
            .any(|s| s.name == "mofa-slides")
    );
    let loaded = PluginLoader::load_into(
        Arc::get_mut(&mut runtime.tool_specs).unwrap(),
        &[skills],
        &[],
    )
    .unwrap();
    assert!(
        loaded.plugin_errors.is_empty(),
        "{:?}",
        loaded.plugin_errors
    );
    assert_eq!(loaded.tool_names, ["pptx_tool"]);
    runtime.plugin_tool_names.extend(loaded.tool_names);

    default_agent_orchestrator()
        .configure_supervisor_store(&data.join("supervisor"))
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "ws://{}/api/ui-protocol/ws?ui_features=session.workspace_cwd.v1",
        listener.local_addr().unwrap()
    );
    let app = crate::api::build_router(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let (mut socket, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let master = SessionKey::with_profile(MAIN_PROFILE_ID, "local", "entry");
    rpc(
        &mut socket,
        "session/open",
        json!({"session_id":master,"profile_id":MAIN_PROFILE_ID,"cwd":work}),
    )
    .await;
    let staged = data
        .join("profiles")
        .join(MAIN_PROFILE_ID)
        .join("data/peers");
    let single = std::env::var("OCTOS_WORKFLOW_TEST_CHILD").is_ok_and(|v| v == "single");
    let prompts: &[&str] = if single {
        &[EXPLAIN, SINGLE, SINGLE]
    } else if real {
        &[EXPLAIN, MAKE]
    } else {
        &[EXPLAIN, MAKE, MAKE]
    };
    let mut receipts = Vec::new();
    for &prompt in prompts {
        let id = TurnId::new();
        rpc(
            &mut socket,
            "turn/start",
            json!({"session_id":master,"turn_id":id,"input":[{"kind":"text","text":prompt}]}),
        )
        .await;
        completed(&state, &master, &id).await;
        if prompt == EXPLAIN {
            assert!(!work.join(".octos/pptx-page-plan.json").exists());
        } else {
            let runs = staged.parent().unwrap().join("skill-workflows");
            let dirs = std::fs::read_dir(runs)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(dirs.len(), 1);
            let receipt = std::fs::read(dirs[0].path().join("plan.json")).unwrap();
            receipts.push(serde_json::from_slice::<Value>(&receipt).unwrap());
        }
    }
    if !real {
        assert_eq!(
            model.requested.load(Ordering::SeqCst),
            2,
            "exactly one model request per production turn"
        );
    }
    assert_eq!(receipts.len(), prompts.len() - 1);
    assert_eq!(receipts[0]["status"], "admitted", "{receipts:?}");
    assert_eq!(receipts.first(), receipts.last());
    assert_eq!(
        receipts[0]["dispatch"]["assignments"]
            .as_array()
            .unwrap()
            .len(),
        if single { 1 } else { 2 }
    );
    let peers = std::fs::read_dir(&staged)
        .unwrap()
        .flatten()
        .filter(|e| e.path().join("workflow-run").is_file())
        .count();
    assert_eq!(peers, if single { 3 } else { 4 });
    if single {
        let read = |name| {
            serde_json::from_slice::<Value>(&std::fs::read(work.join(".octos").join(name)).unwrap())
                .unwrap()
        };
        let plan = read("pptx-page-plan.json");
        let route = read("pptx-verification-plan.json");
        assert_eq!(plan["require_final_review"], true);
        let digest = pptx_dispatch::digest(&std::fs::read(work.join(single_reference)).unwrap());
        assert_eq!(plan["pages"][0]["reference"]["sha256"], digest);
        eprintln!(
            "single-page admission: bound source {digest}, standalone arbiter and required final review"
        );
        let arbiter = SessionKey(route["arbiter_agent"].as_str().unwrap().into());
        assert!(
            PeerCheckpointHandoff::capture(&staged, MAIN_PROFILE_ID, &arbiter, &work).is_some()
        );
    }
    eprintln!(
        "route test: live={real}, requests={}, peers={peers}, maker jobs={}",
        model.requested.load(Ordering::SeqCst),
        receipts[0]["dispatch"]["assignments"]
            .as_array()
            .unwrap()
            .len()
    );
    if !real {
        check_page_handoffs(&work, &staged);
    }
    server.abort();
}

/// Replay two bound native publications to exercise the scheduling boundary.
/// The fixture supplies the signed result shapes; it does not assess artwork.
fn check_page_handoffs(work: &Path, peers: &Path) {
    let plan: Value =
        serde_json::from_slice(&std::fs::read(work.join(".octos/pptx-page-plan.json")).unwrap())
            .unwrap();
    let scheduler = default_agent_orchestrator();
    let store = SupervisorStore::new(
        &std::path::PathBuf::from(std::env::var_os("OCTOS_DATA_DIR").unwrap()).join("supervisor"),
    );
    let count_parent = || {
        store
            .load_state()
            .unwrap()
            .continuations
            .values()
            .filter(|c| {
                c.metadata
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    == plan["coordinator_session"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("session:")
            })
            .count()
    };
    let router = |row: &Value, field: &str| {
        let caller = SessionKey(row[field].as_str().unwrap().to_owned());
        let stage = PeerCheckpointHandoff::capture(peers, MAIN_PROFILE_ID, &caller, work).unwrap();
        pptx_dispatch::PublicationRouter {
            root: peers.to_owned(),
            profile: MAIN_PROFILE_ID.into(),
            caller,
            stage,
            turn: "scheduling-fixture".into(),
        }
    };
    let revision = |kind: &str, bytes: &[u8]| {
        let hash = pptx_dispatch::digest(bytes);
        let id = format!(
            "{kind}-{}",
            (0..8)
                .map(|i| &hash[i * 8..i * 8 + 8])
                .collect::<Vec<_>>()
                .join("-")
        );
        (hash, id)
    };
    let mut replay = Vec::new();
    for (n, row) in plan["pages"].as_array().unwrap().iter().enumerate() {
        let id = &row["id"];
        let path = work.join(row["candidate"].as_str().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&json!({"page":id})).unwrap();
        std::fs::write(path, &bytes).unwrap();
        let (hash, candidate_id) = revision("candidate", &bytes);
        let bound = json!({"path":row["candidate"],"sha256":hash});
        let mut published = json!({"candidate_id":candidate_id,"candidate":bound,"ready_for_independent_review":true,
            "handoff":{"kind":"page_candidate_ready","page_id":id,"maker_session":row["maker_session"],"candidate_id":candidate_id,"candidate":bound,"review_request_template":{}}});
        let maker = router(row, "maker_session");
        assert!(maker.observe(
            scheduler,
            &maker.caller.0,
            &json!({"action":"page_publish"}),
            &mut published
        ));
        assert_eq!(
            published["review_dispatch"]["status"], "queued",
            "{published}"
        );
        assert_eq!(published["review_dispatch"]["supervisor_notified"], false);
        assert_eq!(count_parent(), 0);
        let bytes=serde_json::to_vec(&json!({"page_id":id,"accepted":true,"reviewer_session":row["reviewer_session"],"candidate_sha256":hash})).unwrap();
        let (verdict_hash, verdict_id) = revision("verdict", &bytes);
        let archive = work.join(".octos/page-verdicts");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(format!("{verdict_hash}.json")), &bytes).unwrap();
        std::fs::write(work.join(row["review"].as_str().unwrap()), bytes).unwrap();
        let mut result =
            json!({"page":id,"accepted":true,"candidate_id":candidate_id,"verdict_id":verdict_id});
        let reviewer = router(row, "reviewer_session");
        assert!(reviewer.observe(
            scheduler,
            &reviewer.caller.0,
            &json!({"action":"page_review_submit"}),
            &mut result
        ));
        assert_eq!(
            result["cover_workflow"]["assembly_ready"],
            n + 1 == plan["pages"].as_array().unwrap().len(),
            "{result}"
        );
        assert_eq!(
            count_parent(),
            usize::from(result["cover_workflow"]["assembly_ready"] == true)
        );
        replay.push((reviewer, result));
    }
    for (reviewer, mut result) in replay {
        assert!(reviewer.observe(
            scheduler,
            &reviewer.caller.0,
            &json!({"action":"page_review_submit"}),
            &mut result
        ));
        assert_eq!(result["cover_workflow"]["assembly_ready"], true, "{result}");
        assert_eq!(count_parent(), 1);
    }
}

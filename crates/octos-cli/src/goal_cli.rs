//! Minimal `octos goal` and `octos cron` CLI subcommands (unified on `goals` table & `GoalRunner`).

use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;
use eyre::{Result, bail, eyre};
use futures::{SinkExt, StreamExt};
use octos_server::{
    AppState, AuthIdentity, HarnessTurnBackend, ServerConfig, auth::SOLO_USER_ID, rpc,
};
use octos_store::Store;
use octos_ui_protocol::{GoalRecord, RpcRequest, UserRole, methods};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest};

#[derive(Debug, Subcommand)]
pub enum GoalCommands {
    /// Create a persistent goal (optionally scheduled via --interval or --cron).
    Create {
        #[arg(long)]
        title: String,
        #[arg(long)]
        prompt: String,
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        max_turns: Option<u32>,
        #[arg(long)]
        interval: Option<u64>,
        /// Optional 5-field UTC cron expression (min hour dom month dow).
        #[arg(long)]
        cron: Option<String>,
    },
    /// List goals (optionally filtered by status).
    List {
        #[arg(long)]
        status: Option<String>,
    },
    /// Show detailed status of a goal.
    Status { goal_id: String },
    /// Pause an active goal.
    Pause { goal_id: String },
    /// Resume a paused/failed goal.
    Resume { goal_id: String },
    /// Immediately run one turn of a goal.
    Run { goal_id: String },
    /// Delete a goal.
    Delete { goal_id: String },
}

#[derive(Debug, Subcommand)]
pub enum CronCommands {
    /// Create a cron-scheduled goal (5-field UTC cron expression).
    Create {
        #[arg(long)]
        cron: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        prompt: String,
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        max_turns: u32,
    },
    /// List cron-scheduled goals.
    List,
    /// Delete a cron-scheduled goal.
    Delete { goal_id: String },
}

fn print_row(g: &GoalRecord) {
    let sched = match (g.cron_expr.as_deref(), g.interval_secs) {
        (Some(c), _) => format!("cron:{c}"),
        (None, Some(s)) => format!("every:{s}s"),
        (None, None) => "manual".into(),
    };
    println!(
        "{}\t{}\t{}/{}\t{}\t{}",
        g.id,
        g.status.as_str(),
        g.turns_run,
        g.max_turns,
        sched,
        g.title
    );
}

fn print_detail(g: &GoalRecord) {
    println!(
        "id:        {}\ntitle:     {}\nstatus:    {}\nturns:     {}/{}\nworkspace: {}",
        g.id,
        g.title,
        g.status.as_str(),
        g.turns_run,
        g.max_turns,
        g.workspace_root
    );
    if let Some(ref c) = g.cron_expr {
        println!("cron:      {c}");
    }
    if let Some(iv) = g.interval_secs {
        println!("interval:  {iv}s");
    }
    println!("prompt:    {}", g.prompt);
    if let Some(ref s) = g.last_summary {
        println!("summary:   {s}");
    }
    if let Some(ref e) = g.last_error {
        println!("error:     {e}");
    }
}

async fn call_goal_rpc(
    data_dir: &PathBuf,
    server: Option<&str>,
    token: Option<&str>,
    method: &str,
    params: Value,
) -> Result<Value> {
    if let Some(srv) = server {
        let base = srv.trim_end_matches('/');
        let ws_url = if let Some(r) = base.strip_prefix("https://") {
            format!("wss://{r}/api/ui-protocol/ws")
        } else if let Some(r) = base.strip_prefix("http://") {
            format!("ws://{r}/api/ui-protocol/ws")
        } else if base.starts_with("ws://") || base.starts_with("wss://") {
            format!("{base}/api/ui-protocol/ws")
        } else {
            format!("ws://{base}/api/ui-protocol/ws")
        };
        let mut req = ws_url.into_client_request()?;
        let tok = token
            .map(ToOwned::to_owned)
            .or_else(|| std::env::var("OCTOS_TOKEN").ok());
        if let Some(t) = tok.filter(|s| !s.trim().is_empty()) {
            req.headers_mut()
                .insert("Authorization", format!("Bearer {}", t.trim()).parse()?);
        }
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
        let frame = RpcRequest::new("cli-1", method, params);
        ws.send(WsMessage::Text(serde_json::to_string(&frame)?.into()))
            .await?;
        while let Some(msg) = ws.next().await {
            let WsMessage::Text(text) = msg? else {
                continue;
            };
            let v: Value = serde_json::from_str(&text)?;
            if v.get("id") == Some(&json!("cli-1")) {
                let _ = ws.close(None).await;
                if let Some(err) = v.get("error") {
                    bail!(
                        "RPC error ({}): {}",
                        err["code"].as_i64().unwrap_or(-1),
                        err["message"].as_str().unwrap_or("RPC error")
                    );
                }
                return Ok(v.get("result").cloned().unwrap_or(json!({})));
            }
        }
        bail!("server closed connection before replying");
    }

    let store = Arc::new(Store::open(data_dir)?);
    let cwd = std::env::current_dir().unwrap_or_else(|_| data_dir.clone());
    let user = store.ensure_user_with_id(
        SOLO_USER_ID,
        "local@octos.local",
        "Local Owner",
        UserRole::Admin,
    )?;
    let _ = store.upsert_profile(&user.id, &user.name, Some(&cwd.to_string_lossy()));
    let state = AppState::new(
        ServerConfig::new("127.0.0.1:0".parse()?, true, cwd),
        store.clone(),
        Arc::new(
            HarnessTurnBackend::new()
                .with_data_dir(data_dir.to_path_buf())
                .with_store(store)
                .with_allow_full_permission(true)
                .with_allow_private_mcp_urls(true),
        ),
    );
    let id = AuthIdentity {
        user,
        is_admin_token: false,
        raw_token: None,
    };
    rpc::dispatch(&state, &id, method, params)
        .await
        .map_err(|e| eyre!("RPC error ({}): {}", e.code, e.message))
}

pub async fn run_goal(
    data_dir: PathBuf,
    server: Option<String>,
    token: Option<String>,
    action: GoalCommands,
) -> Result<()> {
    let (srv, tok) = (server.as_deref(), token.as_deref());
    match action {
        GoalCommands::Create {
            title,
            prompt,
            workspace,
            max_turns,
            interval,
            cron,
        } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_CREATE,
                json!({
                    "title": title, "prompt": prompt,
                    "workspace_root": workspace.map(|p| p.to_string_lossy().to_string()),
                    "max_turns": max_turns, "interval_secs": interval, "cron_expr": cron,
                }),
            )
            .await?;
            print_row(&serde_json::from_value::<GoalRecord>(res["goal"].clone())?);
        }
        GoalCommands::List { status } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_LIST,
                json!({ "status": status }),
            )
            .await?;
            let goals: Vec<GoalRecord> = serde_json::from_value(res["goals"].clone())?;
            if goals.is_empty() {
                println!("No goals found.");
            } else {
                goals.iter().for_each(print_row);
            }
        }
        GoalCommands::Status { goal_id } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_GET,
                json!({ "goal_id": goal_id }),
            )
            .await?;
            print_detail(&serde_json::from_value::<GoalRecord>(res["goal"].clone())?);
        }
        GoalCommands::Pause { goal_id } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_UPDATE,
                json!({ "goal_id": goal_id, "status": "paused" }),
            )
            .await?;
            print_row(&serde_json::from_value::<GoalRecord>(res["goal"].clone())?);
        }
        GoalCommands::Resume { goal_id } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_UPDATE,
                json!({ "goal_id": goal_id, "status": "active" }),
            )
            .await?;
            print_row(&serde_json::from_value::<GoalRecord>(res["goal"].clone())?);
        }
        GoalCommands::Run { goal_id } => {
            let res = call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_RUN_NOW,
                json!({ "goal_id": goal_id }),
            )
            .await?;
            print_detail(&serde_json::from_value::<GoalRecord>(res["goal"].clone())?);
        }
        GoalCommands::Delete { goal_id } => {
            call_goal_rpc(
                &data_dir,
                srv,
                tok,
                methods::GOAL_DELETE,
                json!({ "goal_id": goal_id }),
            )
            .await?;
            println!("Deleted goal {goal_id}");
        }
    }
    Ok(())
}

pub async fn run_cron(
    data_dir: PathBuf,
    server: Option<String>,
    token: Option<String>,
    action: CronCommands,
) -> Result<()> {
    match action {
        CronCommands::Create {
            cron,
            title,
            prompt,
            workspace,
            max_turns,
        } => {
            run_goal(
                data_dir,
                server,
                token,
                GoalCommands::Create {
                    title,
                    prompt,
                    workspace,
                    max_turns: Some(max_turns),
                    interval: None,
                    cron: Some(cron),
                },
            )
            .await
        }
        CronCommands::List => {
            let res = call_goal_rpc(
                &data_dir,
                server.as_deref(),
                token.as_deref(),
                methods::GOAL_LIST,
                json!({}),
            )
            .await?;
            let goals: Vec<GoalRecord> = serde_json::from_value(res["goals"].clone())?;
            let sched: Vec<_> = goals
                .into_iter()
                .filter(|g| g.cron_expr.is_some())
                .collect();
            if sched.is_empty() {
                println!("No cron schedules found.");
            } else {
                sched.iter().for_each(print_row);
            }
            Ok(())
        }
        CronCommands::Delete { goal_id } => {
            run_goal(data_dir, server, token, GoalCommands::Delete { goal_id }).await
        }
    }
}

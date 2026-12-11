//! Minimal `octos` CLI: `chat`, `serve`, `init`, `mcp`, `user`.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use eyre::{Result, eyre};
use octos_server::{
    DefaultTurnBackend, ServerConfig, TurnBackend, TurnEvent, TurnRequest,
    auth::{LOGIN_LINK_TTL_SECS, SOLO_USER_ID},
};
use octos_store::Store;
use octos_ui_protocol::{McpTransport, PermissionProfile, UserRole};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(name = "octos", version, about = "Minimal Octos AI coding assistant")]
struct Cli {
    /// Override data directory (default: ~/.octos or $OCTOS_DATA_DIR).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Interactive terminal chat (or single-shot with --prompt).
    Chat {
        /// Optional one-shot prompt (exits after one turn).
        #[arg(short, long)]
        prompt: Option<String>,
        /// Resume or create a specific session ID.
        #[arg(long)]
        session: Option<String>,
        /// Workspace root directory (default: current directory).
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        /// Override model name.
        #[arg(short, long)]
        model: Option<String>,
        /// Reasoning effort (low | medium | high).
        #[arg(long)]
        effort: Option<String>,
    },

    /// Start the thin HTTP + WebSocket server for octoscode-web.
    Serve {
        /// Bind host (default: 127.0.0.1).
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port (default: 8080).
        #[arg(short, long, default_value_t = 8080)]
        port: u16,
        /// Enable fail-closed local single-user solo mode (loopback, no reverse proxy; or $OCTOS_SOLO_LOGIN=1).
        #[arg(long, default_value_t = false)]
        solo: bool,
        /// Optional static admin token (or $OCTOS_ADMIN_TOKEN; otherwise persisted in store).
        #[arg(long)]
        admin_token: Option<String>,
        /// Default workspace root directory.
        #[arg(short, long)]
        workspace: Option<PathBuf>,
    },

    /// Initialize ~/.octos store, local profile, and optional LLM route.
    Init {
        /// Profile display name.
        #[arg(long, default_value = "Local Owner")]
        name: String,
        /// Optional LLM provider (openai | anthropic | gemini | openai_compatible).
        #[arg(long)]
        provider: Option<String>,
        /// Optional provider API base URL.
        #[arg(long)]
        base_url: Option<String>,
        /// Optional default model name.
        #[arg(long)]
        model: Option<String>,
        /// Optional API key (prefer environment variable in CI/scripts).
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Manage external MCP plugin servers (add/remove/list/enable/disable).
    Mcp {
        /// Profile ID to configure (default: local).
        #[arg(long, default_value = SOLO_USER_ID)]
        profile: String,
        #[command(subcommand)]
        action: McpCommands,
    },

    /// Minimal multi-user administration (users, login links, team owner, admin token).
    User {
        #[command(subcommand)]
        action: UserCommands,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommands {
    /// Add an external MCP server (stdio command or HTTP URL).
    Add {
        /// Connector display name (e.g. octos-office, octos-web-tools).
        name: String,
        /// Stdio command executable.
        #[arg(long)]
        command: Option<String>,
        /// Arguments for stdio command (repeatable).
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Environment variables KEY=VALUE for stdio command.
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Remote HTTP/SSE MCP server URL.
        #[arg(long)]
        url: Option<String>,
        /// HTTP headers KEY=VALUE.
        #[arg(long = "header")]
        headers: Vec<String>,
    },
    /// Remove an MCP server by ID or name.
    Remove { id_or_name: String },
    /// List configured MCP servers.
    List,
    /// Enable an MCP server by ID or name.
    Enable { id_or_name: String },
    /// Disable an MCP server by ID or name.
    Disable { id_or_name: String },
}

#[derive(Debug, Subcommand)]
enum UserCommands {
    /// List all users.
    List,
    /// Create a user account.
    Create {
        email: String,
        #[arg(long, default_value = "")]
        name: String,
        #[arg(long, default_value_t = false)]
        admin: bool,
    },
    /// Delete a user by ID or email.
    Delete { id_or_email: String },
    /// Mint a one-time 24h passwordless login link for a user.
    CreateLoginLink {
        id_or_email: String,
        /// Base URL to format the clickable link (e.g. https://octos.example.com).
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Designate the team owner user (by ID or email).
    SetOwner { id_or_email: String },
    /// Generate and persist a fresh admin bootstrap token.
    RotateAdminToken,
}

fn default_data_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".octos")
}

fn parse_kv_pairs(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            return Err(eyre!("expected KEY=VALUE, got `{item}`"));
        };
        map.insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(map)
}

fn resolve_user_id(store: &Store, id_or_email: &str) -> Result<String> {
    if let Some(u) = store.get_user(id_or_email)? {
        return Ok(u.id);
    }
    if let Some(u) = store.get_user_by_email(id_or_email)? {
        return Ok(u.id);
    }
    Err(eyre!("user not found: {id_or_email}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let data_dir = cli
        .data_dir
        .or_else(|| std::env::var_os("OCTOS_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(default_data_dir);
    let store = Arc::new(Store::open(&data_dir)?);

    match cli.command {
        Commands::Chat {
            prompt,
            session,
            workspace,
            model,
            effort,
        } => run_chat(store, prompt, session, workspace, model, effort).await,

        Commands::Serve {
            host,
            port,
            solo,
            admin_token,
            workspace,
        } => {
            let solo = solo
                || matches!(
                    std::env::var("OCTOS_SOLO_LOGIN").as_deref(),
                    Ok("1" | "true" | "TRUE" | "yes")
                );
            let admin_token = admin_token.or_else(|| {
                std::env::var("OCTOS_ADMIN_TOKEN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
            let bind_addr: SocketAddr = format!("{host}:{port}").parse()?;
            let default_ws = workspace
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| data_dir.clone());
            let mut cfg = ServerConfig::new(bind_addr, solo, default_ws);
            cfg.admin_token = admin_token;

            if !solo && cfg.admin_token.is_none() && !store.has_admin_token()? {
                let tok = store.rotate_admin_token()?;
                eprintln!(
                    "Initialized first-run admin token (store it safely; not shown again): {tok}"
                );
            }

            let mode = if solo { "solo (local loopback)" } else { "multi-user" };
            eprintln!("octos serve listening on http://{bind_addr} [{mode}]");
            let backend = Arc::new(DefaultTurnBackend::new());
            octos_server::serve(cfg, store, backend).await
        }

        Commands::Init {
            name,
            provider,
            base_url,
            model,
            api_key,
        } => {
            let cwd = std::env::current_dir()
                .unwrap_or_else(|_| data_dir.clone())
                .to_string_lossy()
                .to_string();
            let user = store.ensure_user_with_id(
                SOLO_USER_ID,
                "local@octos.local",
                &name,
                UserRole::Admin,
            )?;
            let (profile, _) = store.upsert_profile(&user.id, &name, Some(&cwd))?;
            if let Some(prov) = provider {
                let url = base_url.unwrap_or_else(|| match prov.as_str() {
                    "openai" => "https://api.openai.com/v1".into(),
                    "anthropic" => "https://api.anthropic.com/v1".into(),
                    "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai".into(),
                    _ => "http://127.0.0.1:8000/v1".into(),
                });
                let models = model.clone().into_iter().collect::<Vec<_>>();
                store.upsert_llm_route(
                    None,
                    &profile.id,
                    &prov,
                    &prov,
                    &url,
                    api_key.as_deref(),
                    &models,
                    true,
                )?;
            }
            if let Some(m) = model {
                store.set_profile_default_model(&profile.id, &m, None)?;
            }
            println!(
                "Initialized octos at {} (profile: {})",
                data_dir.display(),
                profile.id
            );
            Ok(())
        }

        Commands::Mcp { profile, action } => run_mcp(&store, &profile, action),

        Commands::User { action } => run_user(&store, action),
    }
}

async fn run_chat(
    store: Arc<Store>,
    prompt: Option<String>,
    session_id: Option<String>,
    workspace: Option<PathBuf>,
    model: Option<String>,
    effort: Option<String>,
) -> Result<()> {
    let ws = workspace
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| store.data_dir().to_path_buf());
    let ws_str = ws.to_string_lossy().to_string();

    let user = store.ensure_user_with_id(
        SOLO_USER_ID,
        "local@octos.local",
        "Local Owner",
        UserRole::Admin,
    )?;
    let _ = store.upsert_profile(&user.id, &user.name, Some(&ws_str));
    let (sess, _) = store.open_or_create_session(
        session_id.as_deref(),
        &user.id,
        &user.id,
        &ws_str,
        None,
        None,
    )?;
    let backend: Arc<dyn TurnBackend> = Arc::new(DefaultTurnBackend::new());

    if let Some(single) = prompt {
        execute_cli_turn(&store, &backend, &sess.session_id, &user.id, &ws_str, &single, model.as_deref(), effort.as_deref()).await?;
        return Ok(());
    }

    eprintln!("octos chat (session: {}, workspace: {}) — type /exit to quit", sess.session_id, ws_str);
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let input = line?;
        let trimmed = input.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "/exit" | "/quit") {
            break;
        }
        execute_cli_turn(
            &store,
            &backend,
            &sess.session_id,
            &user.id,
            &ws_str,
            trimmed,
            model.as_deref(),
            effort.as_deref(),
        )
        .await?;
        let _ = stdout.flush();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_cli_turn(
    store: &Store,
    backend: &Arc<dyn TurnBackend>,
    session_id: &str,
    profile_id: &str,
    workspace_root: &str,
    input: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<()> {
    let turn_id = format!("trn_{}", Uuid::now_v7().simple());
    let history = store.list_messages_after(session_id, 0)?;
    store.append_message(session_id, Some(&turn_id), "user", input, None, &[], &[], None)?;

    let profile = store.get_profile(profile_id)?;
    let llm_route = store
        .list_llm_routes(profile_id)?
        .into_iter()
        .next();
    let mcp_connectors = store.list_mcp_connectors(profile_id)?;

    let req = TurnRequest {
        session_id: session_id.to_string(),
        turn_id: turn_id.clone(),
        workspace_root: workspace_root.to_string(),
        input: input.to_string(),
        media: Vec::new(),
        history,
        permission_profile: PermissionProfile::Sandbox,
        model: model
            .map(ToOwned::to_owned)
            .or_else(|| profile.as_ref().and_then(|p| p.default_model.clone())),
        effort: effort
            .map(ToOwned::to_owned)
            .or_else(|| profile.as_ref().and_then(|p| p.default_effort.clone())),
        llm_route,
        mcp_connectors,
    };

    let (tx, mut rx) = mpsc::channel::<TurnEvent>(64);
    let _handle = backend.start_turn(req, tx).await?;

    let mut out = io::stdout();
    let mut accumulated = String::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            TurnEvent::MessageDelta { delta } => {
                accumulated.push_str(&delta);
                let _ = write!(out, "{delta}");
                let _ = out.flush();
            }
            TurnEvent::ToolStarted { name, .. } => {
                eprintln!("[tool] {name}...");
            }
            TurnEvent::Completed {
                content,
                reasoning,
                tool_calls,
                usage,
            } => {
                let final_text = if content.is_empty() {
                    accumulated
                } else {
                    content
                };
                store.append_message(
                    session_id,
                    Some(&turn_id),
                    "assistant",
                    &final_text,
                    reasoning.as_deref(),
                    &tool_calls,
                    &[],
                    usage.as_ref(),
                )?;
                println!();
                break;
            }
            TurnEvent::Error { message } => {
                eprintln!("\n[error] {message}");
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

fn run_mcp(store: &Store, profile: &str, action: McpCommands) -> Result<()> {
    match action {
        McpCommands::Add {
            name,
            command,
            args,
            envs,
            url,
            headers,
        } => {
            let transport = match (command, url) {
                (Some(cmd), None) => McpTransport::Stdio {
                    command: cmd,
                    args,
                    env: parse_kv_pairs(&envs)?,
                },
                (None, Some(u)) => McpTransport::Http {
                    url: u,
                    headers: parse_kv_pairs(&headers)?,
                },
                _ => {
                    return Err(eyre!(
                        "provide exactly one of --command (stdio) or --url (http)"
                    ));
                }
            };
            let conn = store.create_mcp_connector(profile, &name, &transport, true)?;
            println!("Added MCP connector {} ({})", conn.name, conn.id);
        }
        McpCommands::Remove { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.delete_mcp_connector(&conn.id)?;
            println!("Removed MCP connector {} ({})", conn.name, conn.id);
        }
        McpCommands::List => {
            let list = store.list_mcp_connectors(profile)?;
            if list.is_empty() {
                println!("No MCP connectors configured for profile `{profile}`.");
            } else {
                for c in list {
                    let state = if c.enabled { "enabled" } else { "disabled" };
                    let target = match &c.transport {
                        McpTransport::Stdio { command, args, .. } => {
                            format!("stdio: {command} {}", args.join(" "))
                        }
                        McpTransport::Http { url, .. } => format!("http: {url}"),
                    };
                    println!("{}\t{}\t{}\t{}", c.id, c.name, state, target.trim());
                }
            }
        }
        McpCommands::Enable { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.set_mcp_connector_enabled(&conn.id, true)?;
            println!("Enabled MCP connector {}", conn.name);
        }
        McpCommands::Disable { id_or_name } => {
            let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, &id_or_name)? else {
                return Err(eyre!("MCP connector not found: {id_or_name}"));
            };
            store.set_mcp_connector_enabled(&conn.id, false)?;
            println!("Disabled MCP connector {}", conn.name);
        }
    }
    Ok(())
}

fn run_user(store: &Store, action: UserCommands) -> Result<()> {
    match action {
        UserCommands::List => {
            let owner = store.get_team_owner()?;
            for u in store.list_users()? {
                let tag = if owner.as_deref() == Some(u.id.as_str()) {
                    " [team-owner]"
                } else {
                    ""
                };
                println!("{}\t{}\t{}\t{}{}", u.id, u.email, u.name, u.role.as_str(), tag);
            }
        }
        UserCommands::Create { email, name, admin } => {
            let role = if admin { UserRole::Admin } else { UserRole::User };
            let user = store.create_user(&email, &name, role)?;
            let _ = store.upsert_profile(&user.id, &user.name, None);
            println!("Created user {} ({}, role={})", user.id, user.email, user.role.as_str());
        }
        UserCommands::Delete { id_or_email } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            store.delete_user(&uid)?;
            println!("Deleted user {uid}");
        }
        UserCommands::CreateLoginLink {
            id_or_email,
            base_url,
        } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            let (token, expires_at) = store.create_login_link(&uid, LOGIN_LINK_TTL_SECS)?;
            if let Some(base) = base_url {
                println!(
                    "{}/?login={token} (expires {})",
                    base.trim_end_matches('/'),
                    expires_at.to_rfc3339()
                );
            } else {
                println!("login_token={token} (expires {})", expires_at.to_rfc3339());
            }
        }
        UserCommands::SetOwner { id_or_email } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            store.set_team_owner(&uid)?;
            println!("Team owner set to {uid}");
        }
        UserCommands::RotateAdminToken => {
            let token = store.rotate_admin_token()?;
            println!("New admin token: {token}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_five_subcommands() {
        assert!(Cli::try_parse_from(["octos", "chat", "--prompt", "hi"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "serve", "--solo", "--port", "9090"]).is_ok());
        assert!(Cli::try_parse_from(["octos", "init", "--provider", "openai"]).is_ok());
        assert!(
            Cli::try_parse_from(["octos", "mcp", "add", "office", "--command", "octos-office"])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["octos", "user", "list"]).is_ok());
        // Removed legacy commands must not parse
        assert!(Cli::try_parse_from(["octos", "gateway"]).is_err());
        assert!(Cli::try_parse_from(["octos", "cron"]).is_err());
    }
}

//! CLI helper routines: OASP context persistence, MCP/user subcommands, and route/key resolution.

use std::io::Write;
use std::path::PathBuf;

use eyre::{Result, bail, eyre};
use octos_harness::Session;
use octos_llm::Protocol;
use octos_server::auth::LOGIN_LINK_TTL_SECS;
use octos_server::harness_backend::{
    is_dedicated_env_provider, is_provider_default_url, parse_protocol,
};
use octos_store::Store;
use octos_ui_protocol::{McpTransport, TurnUsage, UserRole};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::{ApiType, McpCommands, UserCommands, parse_kv_pairs, resolve_user_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PersistedOaspContext {
    server_ctx_id: String,
    engine_epoch_id: String,
    known_messages: usize,
    #[serde(default)]
    system_tools_sha256: String,
    #[serde(default)]
    last_message_id: Option<String>,
    model: String,
    base_url: String,
}

pub(super) fn oasp_ctx_path(data_dir: &std::path::Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains("..")
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    Some(
        data_dir
            .join("sessions")
            .join(format!("{session_id}.oasp-ctx.json")),
    )
}

pub(super) fn load_oasp_context(
    data_dir: &std::path::Path,
    session_id: &str,
    model: &str,
    base_url: &str,
    history_len: usize,
    last_message_id: Option<&str>,
) -> Option<octos_llm::ContextSnapshot> {
    let path = oasp_ctx_path(data_dir, session_id)?;
    let raw = std::fs::read(path).ok()?;
    let saved: PersistedOaspContext = serde_json::from_slice(&raw).ok()?;
    if saved.server_ctx_id.is_empty()
        || saved.system_tools_sha256.is_empty()
        || saved.model != model
        || saved.base_url != base_url
        || saved.known_messages != history_len
        || saved.last_message_id.as_deref() != last_message_id
    {
        return None;
    }
    Some(octos_llm::ContextSnapshot {
        server_ctx_id: saved.server_ctx_id,
        engine_epoch_id: saved.engine_epoch_id,
        known_messages: saved.known_messages,
        system_tools_sha256: saved.system_tools_sha256,
    })
}

pub(super) fn save_oasp_context(
    data_dir: &std::path::Path,
    session_id: &str,
    snapshot: &octos_llm::ContextSnapshot,
    model: &str,
    base_url: &str,
    last_message_id: Option<&str>,
) -> Result<bool> {
    if snapshot.system_tools_sha256.is_empty() {
        return Ok(false);
    }
    let Some(path) = oasp_ctx_path(data_dir, session_id) else {
        return Ok(false);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = PersistedOaspContext {
        server_ctx_id: snapshot.server_ctx_id.clone(),
        engine_epoch_id: snapshot.engine_epoch_id.clone(),
        known_messages: snapshot.known_messages,
        system_tools_sha256: snapshot.system_tools_sha256.clone(),
        last_message_id: last_message_id.map(str::to_string),
        model: model.to_string(),
        base_url: base_url.to_string(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("oasp-ctx"),
        Uuid::now_v7().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(true)
}

pub(super) fn persist_oasp_ctx_if_tracked(
    protocol: Protocol,
    data_dir: &std::path::Path,
    session_id: Option<&str>,
    session: &Session,
    model: &str,
    base_url: &str,
    last_message_id: Option<&str>,
) -> bool {
    if protocol != Protocol::Oasp {
        return false;
    }
    let (Some(sid), Some(snapshot), Some(last_id)) =
        (session_id, session.context_snapshot(), last_message_id)
    else {
        return false;
    };
    match save_oasp_context(data_dir, sid, &snapshot, model, base_url, Some(last_id)) {
        Ok(saved) => saved,
        Err(err) => {
            eprintln!("warning: could not persist OASP session context: {err}");
            false
        }
    }
}

/// Pin and detach the session context when persisted for cross-process `--session`
/// resume; otherwise drop it cleanly before exiting. Always reaps child commands.
pub(super) async fn finish_session(mut session: Session, keep_server_ctx: bool) {
    if keep_server_ctx {
        session.stop_all_commands_and_wait().await;
        match tokio::time::timeout(std::time::Duration::from_secs(5), session.pin_context()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("warning: the provider did not pin the session's context: {error}")
            }
            Err(_) => {
                eprintln!("warning: the provider did not pin the session's context in time")
            }
        }
        session.detach_context();
    } else {
        close(session).await;
    }
}

/// Ends the session before the process does: on its way out nothing would
/// wait for the provider to let go of the session's context. A provider that
/// does not, or takes longer than a few seconds over it, is said, and what
/// the session came to stands: leaving is not held up by a provider that
/// has stopped answering.
pub(super) async fn close(session: Session) {
    match tokio::time::timeout(std::time::Duration::from_secs(5), session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: the provider kept the session's context: {error}"),
        Err(_) => {
            eprintln!("warning: the provider did not let go of the session's context in time")
        }
    }
}

pub(super) fn persist_turn_if_tracked(
    store: &Option<Store>,
    session_id: Option<&str>,
    prompt: &str,
    result: &octos_harness::TurnResult,
    reasoning: Option<&str>,
    tool_calls: &[octos_ui_protocol::ToolCallRecord],
) -> Option<String> {
    let (Some(store), Some(sid)) = (store, session_id) else {
        return None;
    };
    let tid = format!("trn_{}", Uuid::now_v7().simple());
    let _ = store.append_message(sid, Some(&tid), "user", prompt, None, &[], &[], None);
    let usage = TurnUsage {
        input_tokens: result.usage.input_tokens,
        output_tokens: result.usage.output_tokens,
        cache_read_tokens: result.usage.cache_read_tokens,
        cache_write_tokens: 0,
        ..Default::default()
    };
    store
        .append_message(
            sid,
            Some(&tid),
            "assistant",
            &result.text,
            reasoning,
            tool_calls,
            &[],
            Some(&usage),
        )
        .ok()
        .map(|msg| msg.id)
}

pub(super) fn show_result(json_output: bool, model: &str, result: octos_harness::TurnResult) {
    if json_output {
        println!(
            "{}",
            json!({"text": result.text, "model": model, "usage": result.usage})
        );
    } else {
        println!();
    }
}

pub(super) fn run_mcp(store: &Store, profile: &str, action: McpCommands) -> Result<()> {
    match action {
        McpCommands::Add {
            name,
            command,
            args,
            envs,
            url,
            headers,
            trailing,
        } => {
            let (resolved_cmd, resolved_args) = if command.is_none() && !trailing.is_empty() {
                let mut iter = trailing.into_iter();
                let cmd = iter.next();
                let mut combined = args;
                combined.extend(iter);
                (cmd, combined)
            } else {
                (command, args)
            };
            let transport = match (resolved_cmd, url) {
                (Some(cmd), None) => McpTransport::Stdio {
                    command: cmd,
                    args: resolved_args,
                    env: parse_kv_pairs(&envs)?,
                },
                (None, Some(u)) => McpTransport::Http {
                    url: u,
                    headers: parse_kv_pairs(&headers)?,
                },
                _ => {
                    return Err(eyre!(
                        "provide either `-- <command> [args...]`, `--command <cmd>`, or `--url <http-url>`"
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
        McpCommands::Env {
            id_or_name,
            pairs,
            unset,
        } => {
            let output = update_mcp_env(store, profile, &id_or_name, &pairs, &unset)?;
            println!("{output}");
        }
    }
    Ok(())
}

pub(super) fn update_mcp_env(
    store: &Store,
    profile: &str,
    id_or_name: &str,
    pairs: &[String],
    unset: &[String],
) -> Result<String> {
    let Some(conn) = store.find_mcp_connector_by_id_or_name(profile, id_or_name)? else {
        return Err(eyre!("MCP connector not found: {id_or_name}"));
    };
    let McpTransport::Stdio {
        command,
        args,
        mut env,
    } = conn.transport
    else {
        return Err(eyre!(
            "MCP connector `{}` uses HTTP transport; `octos mcp env` only applies to stdio connectors",
            conn.name
        ));
    };

    if pairs.is_empty() && unset.is_empty() {
        if env.is_empty() {
            return Ok(format!(
                "MCP connector `{}` has no configured environment variables.",
                conn.name
            ));
        }
        let lines: Vec<String> = env
            .iter()
            .map(|(k, v)| format!("{k}={}", octos_store::mask_secret(v)))
            .collect();
        return Ok(lines.join("\n"));
    }

    let mut changed_keys = Vec::new();
    for (k, v) in parse_kv_pairs(pairs)? {
        if k.is_empty() || k.chars().any(char::is_whitespace) {
            return Err(eyre!("invalid environment variable name `{k}`"));
        }
        env.insert(k.clone(), v);
        changed_keys.push(format!("+{k}"));
    }
    for raw in unset {
        let k = raw.trim();
        if !k.is_empty() && env.remove(k).is_some() {
            changed_keys.push(format!("-{k}"));
        }
    }

    let updated = McpTransport::Stdio { command, args, env };
    store.update_mcp_connector(&conn.id, None, Some(&updated), None)?;
    if changed_keys.is_empty() {
        Ok(format!(
            "No environment changes applied to MCP connector `{}`.",
            conn.name
        ))
    } else {
        Ok(format!(
            "Updated encrypted env for MCP connector `{}`: {}",
            conn.name,
            changed_keys.join(", ")
        ))
    }
}

pub(super) fn run_user(store: &Store, action: UserCommands) -> Result<()> {
    match action {
        UserCommands::List => {
            let owner = store.get_team_owner()?;
            for u in store.list_users()? {
                let tag = if owner.as_deref() == Some(u.id.as_str()) {
                    " [team-owner]"
                } else {
                    ""
                };
                println!(
                    "{}\t{}\t{}\t{}{}",
                    u.id,
                    u.email,
                    u.name,
                    u.role.as_str(),
                    tag
                );
            }
        }
        UserCommands::Create { email, name, admin } => {
            let role = if admin {
                UserRole::Admin
            } else {
                UserRole::User
            };
            let user = store.create_user(&email, &name, role)?;
            let _ = store.upsert_profile(&user.id, &user.name, None);
            println!(
                "Created user {} ({}, role={})",
                user.id,
                user.email,
                user.role.as_str()
            );
        }
        UserCommands::Delete { id_or_email } => {
            let uid = resolve_user_id(store, &id_or_email)?;
            store.delete_user(&uid)?;
            println!("User deleted.");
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
            println!("Team owner updated.");
        }
        UserCommands::RotateAdminToken => {
            let token = store.rotate_admin_token()?;
            println!("New admin token: {token}");
        }
    }
    Ok(())
}

pub(super) fn resolve_cli_primary_route_with(
    api_type: Option<ApiType>,
    provider: Option<&str>,
    base_url_override: Option<&str>,
    cli_api_key: Option<&str>,
    stored_route: Option<&octos_store::LlmRouteSecret>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(Protocol, String, Option<String>)> {
    let saved = stored_route.filter(|_| api_type.is_none() && provider.is_none());
    let primary_provider_name = provider
        .or_else(|| saved.map(|r| r.config.provider.as_str()))
        .unwrap_or("");
    let (protocol, default_url, env_keys) = if is_dedicated_env_provider(primary_provider_name) {
        let settings = parse_protocol(primary_provider_name);
        if api_type.is_some_and(|at| at.settings().0 != settings.0) {
            bail!("--api-type conflicts with --provider `{primary_provider_name}`");
        }
        settings
    } else if let Some(at) = api_type {
        at.settings()
    } else if primary_provider_name.is_empty() {
        ApiType::Openai.settings()
    } else {
        parse_protocol(primary_provider_name)
    };
    let saved_url = saved
        .map(|r| r.config.base_url.trim())
        .filter(|u| !u.is_empty())
        .unwrap_or(default_url);
    let base_url = base_url_override
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(saved_url);
    // URL paths can be case sensitive, even when the host is unchanged.
    let stored_primary_key = saved
        .filter(|_| base_url.trim_end_matches('/') == saved_url.trim_end_matches('/'))
        .and_then(|r| r.api_key.as_deref());
    let api_key = resolve_cli_primary_api_key_with(
        primary_provider_name,
        base_url,
        protocol,
        env_keys,
        cli_api_key,
        stored_primary_key,
        env,
    );
    Ok((protocol, base_url.to_owned(), api_key))
}

pub(super) fn resolve_cli_primary_api_key_with(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    cli_api_key: Option<&str>,
    stored_api_key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(k) = cli_api_key.filter(|v| !v.trim().is_empty()) {
        return Some(k.to_string());
    }
    if is_dedicated_env_provider(provider) {
        if is_provider_default_url(provider, base_url)
            && let Some(k) = env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.is_empty()))
        {
            return Some(k);
        }
        return stored_api_key
            .filter(|v| !v.trim().is_empty())
            .map(ToOwned::to_owned);
    }
    if protocol == Protocol::Oasp {
        // Chat and memory use the gateway's bound key, then its own env keys.
        return stored_api_key
            .filter(|key| !key.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env_keys
                    .iter()
                    .find_map(|k| env(k).filter(|v| !v.trim().is_empty()))
            });
    }
    env("OCTOS_API_KEY")
        .filter(|v| !v.is_empty())
        .or_else(|| {
            env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.is_empty()))
        })
        .or_else(|| {
            stored_api_key
                .filter(|v| !v.trim().is_empty())
                .map(ToOwned::to_owned)
        })
}

pub(super) fn resolve_cli_fallback_api_key(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    route_api_key: Option<&str>,
) -> Option<String> {
    resolve_cli_fallback_api_key_with(provider, base_url, protocol, env_keys, route_api_key, |k| {
        std::env::var(k).ok()
    })
}

pub(super) fn resolve_cli_fallback_api_key_with(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    route_api_key: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(k) = route_api_key.filter(|v| !v.trim().is_empty()) {
        return Some(k.to_string());
    }
    if is_dedicated_env_provider(provider) && !is_provider_default_url(provider, base_url) {
        return None;
    }
    env_keys
        .iter()
        .find_map(|k| env(k).filter(|v| !v.is_empty()))
        .and_then(|raw| {
            if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) {
                octos_llm::vertex::load_credential_json(&raw).ok()
            } else {
                Some(raw)
            }
        })
}

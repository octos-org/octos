//! `octos migrate`: move a v2 (`main`) data directory into the 3.0 store.
//!
//! Reads the v2 `config.json`, `profiles/<id>.json` and the per-profile JSONL
//! session files; writes LLM routes, MCP servers and sessions into
//! `octos.db`. The v2 files are read, never changed. Every target row has a
//! stable id, so a second run finds nothing left to do.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr, bail, eyre};
use octos_server::auth::SOLO_USER_ID;
use octos_store::Store;
use octos_ui_protocol::{McpTransport, ToolCallRecord, UserRole};
use serde_json::Value;

/// Base URLs of the v2 provider names that speak the OpenAI wire protocol.
/// `openai`, `anthropic`, `gemini` and `oasp` need none: 3.0 knows their
/// defaults.
const PROVIDER_URLS: &[(&str, &str)] = &[
    ("deepseek", "https://api.deepseek.com/v1"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("moonshot-coding", "https://api.kimi.com/coding/v1"),
    ("kimi-coding", "https://api.kimi.com/coding/v1"),
    ("moonshot", "https://api.moonshot.ai/v1"),
    ("kimi", "https://api.moonshot.ai/v1"),
    (
        "dashscope",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
    ),
    ("qwen", "https://dashscope.aliyuncs.com/compatible-mode/v1"),
    ("minimax-cn", "https://api.minimaxi.com/v1"),
    ("minimaxi", "https://api.minimaxi.com/v1"),
    ("minimax-coding", "https://api.minimax.io/v1"),
    ("minimax", "https://api.minimax.io/v1"),
    ("zai-coding", "https://api.z.ai/api/coding/paas/v4"),
    ("z.ai-coding", "https://api.z.ai/api/coding/paas/v4"),
    ("glm-coding", "https://api.z.ai/api/coding/paas/v4"),
    ("zai", "https://api.z.ai/api/paas/v4"),
    ("z.ai", "https://api.z.ai/api/paas/v4"),
    ("zhipu", "https://open.bigmodel.cn/api/paas/v4"),
    ("glm", "https://open.bigmodel.cn/api/paas/v4"),
    ("nvidia", "https://integrate.api.nvidia.com/v1"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("ollama", "http://localhost:11434/v1"),
    ("orcarouter", "https://api.orcarouter.ai/v1"),
    ("nodecode", "https://api.nodecode.ai/v1"),
    ("r9s", "https://api.r9s.ai/v1"),
];

/// v2 config sections that now live in an extension: (key, extension).
const EXTENSION_SECTIONS: &[(&str, &str)] = &[
    ("channels", "channels"),
    ("voice", "voice"),
    ("browser", "web-tools"),
    ("web_search", "web-tools"),
    ("deep_search", "web-tools"),
    ("office", "office"),
    ("pptx", "office"),
];

#[derive(Debug, clap::Args)]
pub struct MigrateArgs {
    /// v2 data directory (default: the data directory being migrated into).
    #[arg(long)]
    from: Option<PathBuf>,
    /// Print what would be migrated; write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Migrate without asking for confirmation.
    #[arg(long, short)]
    yes: bool,
}

/// One v2 configuration source and the 3.0 user/profile it lands in.
#[derive(Debug)]
struct Source {
    /// `config.json` or `profiles/<id>.json`, for messages.
    file: PathBuf,
    /// `config` or the v2 profile id: names this source's route and
    /// session ids, so two sources landing in one profile never collide.
    key: String,
    profile_id: String,
    email: String,
    name: String,
    admin: bool,
    /// The source whose primary route becomes the profile default.
    default: bool,
    routes: Vec<Route>,
    mcp: Vec<(String, McpTransport, bool)>,
    effort: Option<String>,
    sessions_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
struct Route {
    id: String,
    provider: String,
    label: String,
    base_url: String,
    api_key: Option<String>,
    model: String,
}

#[derive(Debug)]
struct Session {
    id: String,
    profile_id: String,
    title: String,
    file: PathBuf,
    rows: Vec<Row>,
    /// Rows already in the store from an earlier, interrupted run.
    stored: usize,
    media: usize,
}

#[derive(Debug, Clone)]
struct Row {
    role: &'static str,
    content: String,
    reasoning: Option<String>,
    tool_calls: Vec<ToolCallRecord>,
}

/// Everything still to do. Built against the current store, so a finished
/// migration plans nothing.
#[derive(Debug, Default)]
struct Plan {
    users: Vec<(String, String, String, bool)>,
    routes: Vec<(String, Route, bool)>,
    defaults: Vec<(String, String, Option<String>)>,
    mcp: Vec<(String, String, McpTransport, bool)>,
    sessions: Vec<Session>,
    copies: Vec<(PathBuf, PathBuf)>,
    notes: Vec<String>,
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.users.is_empty()
            && self.routes.is_empty()
            && self.defaults.is_empty()
            && self.mcp.is_empty()
            && self.sessions.is_empty()
            && self.copies.is_empty()
    }
}

pub fn run(data_dir: &Path, args: MigrateArgs) -> Result<()> {
    run_with(data_dir, args, ask)
}

fn ask(data_dir: &Path) -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!("pass --yes to migrate without a terminal");
    }
    print!("Migrate into {}? [y/N] ", data_dir.display());
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

fn run_with(
    data_dir: &Path,
    args: MigrateArgs,
    confirm: impl FnOnce(&Path) -> Result<bool>,
) -> Result<()> {
    let from = args.from.unwrap_or_else(|| data_dir.to_path_buf());
    if !from.is_dir() {
        bail!("v2 data directory not found: {}", from.display());
    }
    let sources = read_sources(&from)?;
    if sources.is_empty() {
        bail!(
            "{} has no v2 config.json or profiles/*.json to migrate",
            from.display()
        );
    }

    // Plan against a copy, so nothing touches octos.db before the person
    // confirms and the backup is taken.
    let scratch = tempfile::tempdir()?;
    for name in ["octos.db", "octos.db-wal"] {
        if data_dir.join(name).exists() {
            std::fs::copy(data_dir.join(name), scratch.path().join(name))?;
        }
    }
    let plan = plan(&Store::open(scratch.path())?, &from, data_dir, sources)?;

    print_plan(&plan);
    if plan.is_empty() {
        println!("Nothing to migrate: {} is up to date.", data_dir.display());
        return Ok(());
    }
    if args.dry_run {
        println!("Dry run: nothing was written.");
        return Ok(());
    }
    if !args.yes && !confirm(data_dir)? {
        bail!("migration cancelled");
    }

    let backup = backup(&from, data_dir)?;
    println!(
        "Backed up v2 configuration and octos.db to {}",
        backup.display()
    );
    apply(&Store::open(data_dir)?, plan)?;
    println!("Migration complete.");
    Ok(())
}

fn read_json(path: &Path) -> Result<Value> {
    let raw = std::fs::read(path).wrap_err_with(|| format!("cannot read {}", path.display()))?;
    serde_json::from_slice(&raw).wrap_err_with(|| format!("{} is not valid JSON", path.display()))
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn read_sources(from: &Path) -> Result<Vec<Source>> {
    let default_profile = ["default-profile", "active-profile"]
        .iter()
        .find_map(|name| std::fs::read_to_string(from.join(name)).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut sources = Vec::new();

    let config = from.join("config.json");
    if config.exists() {
        let value = read_json(&config)?;
        let env = env_vars(&value);
        let mut routes = Vec::new();
        if let Some(model) = text(&value, "model") {
            routes.extend(route(
                "config",
                0,
                text(&value, "provider").as_deref().unwrap_or("openai"),
                &model,
                text(&value, "base_url"),
                text(&value, "api_type"),
                text(&value, "api_key_env"),
                None,
                &env,
            ));
        }
        for (i, fb) in array(&value, "fallback_models").iter().enumerate() {
            let Some(provider) = text(fb, "provider") else {
                continue;
            };
            let model = text(fb, "model").unwrap_or_default();
            routes.extend(route(
                "config",
                i + 1,
                &provider,
                &model,
                text(fb, "base_url"),
                text(fb, "api_type"),
                text(fb, "api_key_env"),
                None,
                &env,
            ));
        }
        sources.push(Source {
            file: config,
            key: "config".into(),
            profile_id: SOLO_USER_ID.into(),
            email: "local@octos.local".into(),
            name: "Local Owner".into(),
            admin: true,
            default: default_profile.is_none(),
            routes: routes.into_iter().collect::<Result<_>>()?,
            mcp: mcp_servers(&value),
            effort: text(&value, "model_reasoning_effort"),
            sessions_root: from.to_path_buf(),
        });
    }

    let profiles = from.join("profiles");
    let mut files: Vec<PathBuf> = match std::fs::read_dir(&profiles) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect(),
        Err(_) => Vec::new(),
    };
    files.sort();
    for file in files {
        let value = read_json(&file)?;
        let id = text(&value, "id")
            .or_else(|| file.file_stem().map(|s| s.to_string_lossy().into_owned()))
            .ok_or_else(|| eyre!("{} has no profile id", file.display()))?;
        let is_default = default_profile.as_deref() == Some(id.as_str());
        let config = value.get("config").cloned().unwrap_or(Value::Null);
        let env = env_vars(&config);
        let llm = config.get("llm").cloned().unwrap_or(Value::Null);
        let selections = llm
            .get("primary")
            .into_iter()
            .chain(array(&llm, "fallbacks").iter())
            .cloned()
            .collect::<Vec<_>>();
        let mut routes = Vec::new();
        for (i, sel) in selections.iter().enumerate() {
            let r = sel.get("route").cloned().unwrap_or(Value::Null);
            let provider = text(&r, "api_type")
                .filter(|_| text(sel, "family_id").is_none())
                .or_else(|| text(sel, "family_id"))
                .unwrap_or_else(|| "openai".into());
            routes.push(route(
                &id,
                i,
                &provider,
                &text(sel, "model_id").unwrap_or_default(),
                text(&r, "base_url"),
                text(&r, "api_type"),
                text(&r, "api_key_env"),
                text(&r, "label"),
                &env,
            ));
        }
        let effort = llm.get("primary").and_then(|p| text(p, "reasoning_effort"));
        let data_dir = text(&value, "data_dir")
            .map(PathBuf::from)
            .unwrap_or_else(|| profiles.join(&id).join("data"));
        sources.push(Source {
            file: file.clone(),
            key: id.clone(),
            profile_id: if is_default {
                SOLO_USER_ID.into()
            } else {
                id.clone()
            },
            email: text(&value, "email").unwrap_or_else(|| format!("{id}@octos.local")),
            name: text(&value, "name").unwrap_or_else(|| id.clone()),
            admin: is_default || config.get("admin_mode").and_then(Value::as_bool) == Some(true),
            default: is_default,
            routes: routes.into_iter().flatten().collect::<Result<_>>()?,
            mcp: mcp_servers(&config),
            effort,
            sessions_root: data_dir,
        });
    }
    Ok(sources)
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn env_vars(config: &Value) -> HashMap<String, String> {
    config
        .get("env_vars")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// One v2 model selection as a 3.0 route; `None` for an entry with no model.
#[allow(clippy::too_many_arguments)]
fn route(
    owner: &str,
    index: usize,
    provider: &str,
    model: &str,
    base_url: Option<String>,
    api_type: Option<String>,
    api_key_env: Option<String>,
    label: Option<String>,
    env: &HashMap<String, String>,
) -> Option<Result<Route>> {
    if model.trim().is_empty() {
        return None;
    }
    let name = provider.trim().to_ascii_lowercase();
    let wire = match api_type.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("anthropic") => "anthropic",
        Some("gemini" | "google") => "gemini",
        Some("oasp") => "oasp",
        Some(_) => "openai",
        None => match name.as_str() {
            "anthropic" | "claude" => "anthropic",
            "gemini" | "google" => "gemini",
            "oasp" => "oasp",
            _ => "openai",
        },
    };
    let base_url = match base_url {
        Some(url) => url,
        None if matches!(
            name.as_str(),
            "openai" | "anthropic" | "claude" | "gemini" | "google" | "oasp"
        ) || wire == "oasp" =>
        {
            String::new()
        }
        None => match PROVIDER_URLS.iter().find(|(n, _)| *n == name) {
            Some((_, url)) => (*url).to_owned(),
            None => {
                return Some(Err(eyre!(
                    "model route `{provider}/{model}` has no base_url and `{provider}` is not a known provider; add base_url to the v2 config and run again"
                )));
            }
        },
    };
    Some(Ok(Route {
        id: format!("v2-{owner}-{index}"),
        provider: wire.into(),
        label: label.unwrap_or_else(|| provider.trim().to_owned()),
        base_url,
        api_key: api_key_env.and_then(|k| env.get(&k).cloned()),
        model: model.trim().to_owned(),
    }))
}

fn mcp_servers(config: &Value) -> Vec<(String, McpTransport, bool)> {
    array(config, "mcp_servers")
        .iter()
        .enumerate()
        .filter_map(|(i, server)| {
            let name = text(server, "name")
                .or_else(|| text(server, "id"))
                .unwrap_or_else(|| format!("mcp-{}", i + 1));
            let strings = |key: &str| -> BTreeMap<String, String> {
                server
                    .get(key)
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let transport = if let Some(command) = text(server, "command") {
                McpTransport::Stdio {
                    command,
                    args: array(server, "args")
                        .iter()
                        .filter_map(|a| a.as_str().map(ToOwned::to_owned))
                        .collect(),
                    env: strings("env"),
                }
            } else {
                McpTransport::Http {
                    url: text(server, "url")?,
                    headers: strings("headers"),
                }
            };
            let enabled = server
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some((name, transport, enabled))
        })
        .collect()
}

/// v2 session files under a data directory: flat `sessions/*.jsonl` and
/// per-user `users/<base>/sessions/*.jsonl`.
fn session_files(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.join("sessions")];
    if let Ok(users) = std::fs::read_dir(root.join("users")) {
        dirs.extend(
            users
                .filter_map(|e| e.ok())
                .map(|e| e.path().join("sessions")),
        );
    }
    let mut files: Vec<PathBuf> = dirs
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    files
}

/// Reads one v2 transcript: sealed `<name>.segments/*.jsonl` first, then the
/// live file. The first line of each file is the session header; a file
/// without one is 3.0's own transcript copy in the same `sessions/`
/// directory, not a v2 session.
fn read_session(
    file: &Path,
    source_key: &str,
    profile_id: &str,
    root: &Path,
) -> Result<Option<Session>> {
    let first = io::BufReader::new(
        std::fs::File::open(file).wrap_err_with(|| format!("cannot read {}", file.display()))?,
    )
    .lines()
    .map_while(|line| line.ok())
    .find(|line| !line.trim().is_empty());
    let header = first
        .map(|line| serde_json::from_str::<Value>(&line))
        .transpose()
        .wrap_err_with(|| format!("{} line 1 is not valid JSON", file.display()))?;
    if !header.is_some_and(|h| h.get("session_key").is_some()) {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let segments = file.with_extension("segments");
    if let Ok(entries) = std::fs::read_dir(&segments) {
        let mut sealed: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        sealed.sort();
        parts.extend(sealed);
    }
    parts.push(file.to_path_buf());

    let mut title = None;
    let mut media = 0;
    let mut rows: Vec<Row> = Vec::new();
    for part in &parts {
        let reader = io::BufReader::new(
            std::fs::File::open(part)
                .wrap_err_with(|| format!("cannot read {}", part.display()))?,
        );
        for (n, line) in reader.lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&line)
                .wrap_err_with(|| format!("{} line {} is not valid JSON", part.display(), n + 1))?;
            if value.get("role").is_none() {
                if value.get("session_key").is_some() {
                    title = title
                        .or_else(|| text(&value, "title"))
                        .or_else(|| text(&value, "summary"));
                    continue;
                }
                bail!(
                    "{} line {} is neither a header nor a message",
                    part.display(),
                    n + 1
                );
            }
            media += array(&value, "media").len();
            push_row(&mut rows, &value);
        }
    }
    if rows.is_empty() {
        return Ok(None);
    }
    let relative = file.strip_prefix(root).unwrap_or(file).with_extension("");
    let key: String = relative
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let title = title.unwrap_or_else(|| {
        rows.iter()
            .find(|r| r.role == "user")
            .map(|r| r.content.trim().chars().take(60).collect())
            .unwrap_or_else(|| key.clone())
    });
    Ok(Some(Session {
        id: format!("v2-{source_key}-{key}"),
        profile_id: profile_id.to_owned(),
        title,
        file: file.to_path_buf(),
        rows,
        stored: 0,
        media,
    }))
}

/// Folds a v2 row into 3.0's shape: a tool result row becomes the output of
/// the matching call on the assistant message before it.
fn push_row(rows: &mut Vec<Row>, value: &Value) {
    // Content keeps its exact whitespace (code indentation, trailing newline).
    let raw = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let content = raw("content").unwrap_or_default();
    match value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "user" => rows.push(Row {
            role: "user",
            content,
            reasoning: None,
            tool_calls: Vec::new(),
        }),
        "assistant" => rows.push(Row {
            role: "assistant",
            content,
            reasoning: raw("reasoning_content").filter(|r| !r.is_empty()),
            tool_calls: array(value, "tool_calls")
                .iter()
                .map(|call| ToolCallRecord {
                    tool_call_id: text(call, "id").unwrap_or_default(),
                    name: text(call, "name").unwrap_or_default(),
                    arguments: call.get("arguments").cloned().unwrap_or(Value::Null),
                    output: None,
                    is_error: false,
                })
                .collect(),
        }),
        "tool" => {
            let id = text(value, "tool_call_id").unwrap_or_default();
            if let Some(call) = rows
                .iter_mut()
                .rev()
                .find(|r| r.role == "assistant")
                .and_then(|r| r.tool_calls.iter_mut().find(|c| c.tool_call_id == id))
            {
                call.output = Some(content);
            }
        }
        _ => {}
    }
}

fn plan(store: &Store, from: &Path, data_dir: &Path, sources: Vec<Source>) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut seen_sessions = std::collections::HashSet::new();
    for source in &sources {
        let id = &source.profile_id;
        if (store.get_user(id)?.is_none() || store.get_profile(id)?.is_none())
            && !plan.users.iter().any(|(u, ..)| u == id)
        {
            let email = match store.get_user_by_email(&source.email)? {
                Some(other) if other.id != *id => format!("{id}@octos.local"),
                _ => source.email.clone(),
            };
            plan.users
                .push((id.clone(), email, source.name.clone(), source.admin));
        }
        // Routes and the default model are only created: a re-run keeps
        // whatever was changed in 3.0 since.
        let has_default = store
            .list_llm_routes(id)?
            .iter()
            .any(|r| r.config.is_default);
        for (i, route) in source.routes.iter().enumerate() {
            if store.get_llm_route(&route.id)?.is_some() {
                continue;
            }
            let default = source.default && i == 0 && !has_default;
            plan.routes.push((id.clone(), route.clone(), default));
            if route.api_key.is_none() {
                plan.notes.push(format!(
                    "Route `{}` ({}) has no stored key: export OCTOS_API_KEY or the provider's standard key variable before `octos chat`.",
                    route.label, route.model
                ));
            }
        }
        if let Some(primary) = source.routes.first().filter(|_| source.default) {
            let profile = store.get_profile(id)?;
            if profile.and_then(|p| p.default_model).is_none() {
                plan.defaults
                    .push((id.clone(), primary.model.clone(), source.effort.clone()));
            }
        }
        for (name, transport, enabled) in &source.mcp {
            if store.find_mcp_connector_by_id_or_name(id, name)?.is_none()
                && !plan.mcp.iter().any(|(p, n, ..)| p == id && n == name)
            {
                plan.mcp
                    .push((id.clone(), name.clone(), transport.clone(), *enabled));
            }
        }
        for file in session_files(&source.sessions_root) {
            if !seen_sessions.insert(file.clone()) {
                continue;
            }
            let Some(mut session) = read_session(&file, &source.key, id, &source.sessions_root)?
            else {
                continue;
            };
            // A session continued in 3.0 has more rows than v2 and is done;
            // one with fewer was interrupted and gets only its missing rows.
            session.stored = store
                .get_session(&session.id)?
                .map_or(0, |s| s.message_count);
            if session.stored < session.rows.len() {
                if session.media > 0 {
                    plan.notes.push(format!(
                        "{} has {} media attachment(s); they are not imported.",
                        session.file.display(),
                        session.media
                    ));
                }
                plan.sessions.push(session);
            }
        }
        let config = read_json(&source.file)?;
        let config = config.get("config").unwrap_or(&config);
        let gateway = config.get("gateway").unwrap_or(&Value::Null);
        for (key, ext) in EXTENSION_SECTIONS {
            let set = |v: &Value| match v.get(*key) {
                None | Some(Value::Null) => false,
                Some(Value::Array(items)) => !items.is_empty(),
                Some(Value::Object(map)) => !map.is_empty(),
                Some(_) => true,
            };
            if set(config) || set(gateway) {
                let note = format!(
                    "{} uses `{key}`, which is now an extension: run `octos ext install {ext}`.",
                    source
                        .file
                        .strip_prefix(from)
                        .unwrap_or(&source.file)
                        .display()
                );
                if !plan.notes.contains(&note) {
                    plan.notes.push(note);
                }
            }
        }
    }

    // v2 kept memory in memory/MEMORY.md; 3.0 reads <data_dir>/MEMORY.md.
    let memory = from.join("memory").join("MEMORY.md");
    if memory.is_file() && !data_dir.join("MEMORY.md").exists() {
        plan.copies.push((memory, data_dir.join("MEMORY.md")));
    }
    if from != data_dir
        && let Ok(skills) = std::fs::read_dir(from.join("skills"))
    {
        for skill in skills.filter_map(|e| e.ok().map(|e| e.path())) {
            let target = data_dir
                .join("skills")
                .join(skill.file_name().unwrap_or_default());
            if skill.is_dir() && !target.exists() {
                plan.copies.push((skill, target));
            }
        }
    }
    Ok(plan)
}

fn print_plan(plan: &Plan) {
    for (id, email, ..) in &plan.users {
        println!("  user/profile  {id} <{email}>");
    }
    for (profile, route, default) in &plan.routes {
        let marker = if *default { " (default)" } else { "" };
        println!(
            "  model route   {profile}: {} {}{marker}",
            route.label, route.model
        );
    }
    for (profile, model, _) in &plan.defaults {
        println!("  default model {profile}: {model}");
    }
    for (profile, name, ..) in &plan.mcp {
        println!("  mcp server    {profile}: {name}");
    }
    for session in &plan.sessions {
        println!(
            "  session       {}: {} ({} messages, {})",
            session.profile_id,
            session.title,
            session.rows.len() - session.stored,
            session.file.display()
        );
    }
    for (src, dst) in &plan.copies {
        println!("  copy          {} -> {}", src.display(), dst.display());
    }
    for note in &plan.notes {
        println!("note: {note}");
    }
}

/// Copies the v2 configuration files and the current octos.db aside. Session
/// files are only read, so they stay where they are.
fn backup(from: &Path, data_dir: &Path) -> Result<PathBuf> {
    let stamp = octos_store::ms_to_utc(octos_store::now_ms()).format("%Y%m%dT%H%M%SZ");
    let dir = data_dir.join(format!("backup-v2-{stamp}"));
    std::fs::create_dir_all(dir.join("profiles"))?;
    let mut files = vec![
        (from.join("config.json"), dir.join("config.json")),
        (data_dir.join("octos.db"), dir.join("octos.db")),
        (data_dir.join("octos.db-wal"), dir.join("octos.db-wal")),
    ];
    if let Ok(entries) = std::fs::read_dir(from.join("profiles")) {
        for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            if path.extension().is_some_and(|ext| ext == "json") {
                files.push((
                    path.clone(),
                    dir.join("profiles")
                        .join(path.file_name().unwrap_or_default()),
                ));
            }
        }
    }
    for (src, dst) in files {
        if src.is_file() {
            std::fs::copy(&src, &dst)
                .wrap_err_with(|| format!("cannot back up {}", src.display()))?;
        }
    }
    Ok(dir)
}

fn apply(store: &Store, plan: Plan) -> Result<()> {
    for (id, email, name, admin) in &plan.users {
        let role = if *admin {
            UserRole::Admin
        } else {
            UserRole::User
        };
        store.ensure_user_with_id(id, email, name, role)?;
        store.upsert_profile(id, name, None)?;
    }
    for (profile, route, default) in &plan.routes {
        store.upsert_llm_route(
            Some(&route.id),
            profile,
            &route.provider,
            &route.label,
            &route.base_url,
            route.api_key.as_deref(),
            std::slice::from_ref(&route.model),
            *default,
        )?;
    }
    for (profile, model, effort) in &plan.defaults {
        store.set_profile_default_model(profile, model, effort.as_deref())?;
    }
    for (profile, name, transport, enabled) in &plan.mcp {
        store.create_mcp_connector(profile, name, transport, *enabled)?;
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    for session in plan.sessions {
        let workspace = store
            .get_profile(&session.profile_id)?
            .and_then(|p| p.workspace_root)
            .unwrap_or_else(|| home.to_string_lossy().into_owned());
        store.open_or_create_session(
            Some(&session.id),
            &session.profile_id,
            &session.profile_id,
            &workspace,
            None,
            Some(&session.title),
        )?;
        for row in &session.rows[session.stored..] {
            store.append_message(
                &session.id,
                None,
                row.role,
                &row.content,
                row.reasoning.as_deref(),
                &row.tool_calls,
                &[],
                None,
            )?;
        }
    }
    for (src, dst) in &plan.copies {
        copy_tree(src, dst)?;
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let path = entry?.path();
        copy_tree(&path, &dst.join(path.file_name().unwrap_or_default()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(from: &Path, dry_run: bool) -> MigrateArgs {
        MigrateArgs {
            from: Some(from.to_path_buf()),
            dry_run,
            yes: true,
        }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A v2 data directory: CLI config, one default and one other profile,
    /// a session with a tool call (one sealed segment) and memory.
    fn v2_fixture(dir: &Path) {
        write(
            &dir.join("config.json"),
            &json!({
                "provider": "deepseek", "model": "deepseek-chat",
                "fallback_models": [{"provider": "oasp", "model": "o1"}],
                "mcp_servers": [{"name": "files", "command": "mcp-files", "args": ["--root", "/tmp"]}],
                "voice": {"enabled": true},
                "gateway": {"channels": [{"type": "telegram"}]}
            })
            .to_string(),
        );
        write(&dir.join("default-profile"), "coding\n");
        let profile = |id: &str, model: &str| {
            json!({
                "id": id, "name": id, "email": format!("{id}@example.com"),
                "config": {
                    "llm": {
                        "primary": {"family_id": "kimi-coding", "model_id": model, "reasoning_effort": "high",
                                    "route": {"label": "Kimi", "api_key_env": "KIMI_KEY"}},
                        "fallbacks": [{"family_id": "anthropic", "model_id": "claude-x"}]
                    },
                    "env_vars": {"KIMI_KEY": "sk-test"},
                    "mcp_servers": [{"name": "search", "url": "http://127.0.0.1:9000/mcp"}]
                }
            })
            .to_string()
        };
        write(&dir.join("profiles/coding.json"), &profile("coding", "k2"));
        write(&dir.join("profiles/ops.json"), &profile("ops", "k3"));
        let header =
            json!({"schema_version": 1, "session_key": "api:abc", "title": "Fix the build"});
        let row = |v: Value| v.to_string();
        let ts = "2026-12-01T00:00:00Z";
        write(
            &dir.join("profiles/coding/data/sessions/api_abc.segments/000001.jsonl"),
            &[
                header.to_string(),
                row(json!({"role": "user", "content": "hello", "timestamp": ts})),
            ]
            .join("\n"),
        );
        write(
            &dir.join("profiles/coding/data/sessions/api_abc.jsonl"),
            &[
                header.to_string(),
                row(json!({"role": "assistant", "content": "", "timestamp": ts,
                           "tool_calls": [{"id": "c1", "name": "shell", "arguments": {"cmd": "ls"}}]})),
                row(json!({"role": "tool", "content": "a.txt", "tool_call_id": "c1", "timestamp": ts})),
                row(json!({"role": "assistant", "content": "  done\n", "timestamp": ts})),
            ]
            .join("\n"),
        );
        write(&dir.join("memory/MEMORY.md"), "remember me");
        write(&dir.join("skills/review/SKILL.md"), "skill");
    }

    #[test]
    fn dry_run_and_declining_write_nothing() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        v2_fixture(v2.path());
        run(target.path(), args(v2.path(), true)).unwrap();
        let declined = MigrateArgs {
            yes: false,
            ..args(v2.path(), false)
        };
        assert!(run_with(target.path(), declined, |_| Ok(false)).is_err());
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
    }

    #[test]
    fn migrates_routes_mcp_sessions_and_memory_once() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        v2_fixture(v2.path());
        run(target.path(), args(v2.path(), false)).unwrap();

        let store = Store::open(target.path()).unwrap();
        let routes = store.list_llm_routes(SOLO_USER_ID).unwrap();
        let primary = routes
            .iter()
            .find(|r| r.config.id == "v2-coding-0")
            .unwrap();
        assert!(primary.config.is_default);
        assert_eq!(primary.config.base_url, "https://api.kimi.com/coding/v1");
        assert_eq!(primary.api_key.as_deref(), Some("sk-test"));
        let fallback = routes
            .iter()
            .find(|r| r.config.id == "v2-coding-1")
            .unwrap();
        assert_eq!(fallback.config.provider, "anthropic");
        let cli = routes
            .iter()
            .find(|r| r.config.id == "v2-config-0")
            .unwrap();
        assert_eq!(cli.config.base_url, "https://api.deepseek.com/v1");
        assert!(!cli.config.is_default);
        let oasp = routes
            .iter()
            .find(|r| r.config.id == "v2-config-1")
            .unwrap();
        assert_eq!(oasp.config.provider, "oasp");
        let profile = store.get_profile(SOLO_USER_ID).unwrap().unwrap();
        assert_eq!(profile.default_model.as_deref(), Some("k2"));
        assert_eq!(store.list_llm_routes("ops").unwrap().len(), 2);
        assert!(store.get_user("ops").unwrap().is_some());

        let mcp = store.list_mcp_connectors(SOLO_USER_ID).unwrap();
        let mut names: Vec<_> = mcp.iter().map(|c| c.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["files", "search"]);

        let session = store
            .get_session("v2-coding-sessions_api_abc")
            .unwrap()
            .unwrap();
        assert_eq!(session.title, "Fix the build");
        let messages = store.list_messages_after(&session.session_id, 0).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "hello");
        assert_eq!(messages[1].tool_calls[0].output.as_deref(), Some("a.txt"));
        assert_eq!(messages[2].content, "  done\n");

        assert_eq!(
            std::fs::read_to_string(target.path().join("MEMORY.md")).unwrap(),
            "remember me"
        );
        assert!(target.path().join("skills/review/SKILL.md").is_file());
        let backups: Vec<_> = std::fs::read_dir(target.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("backup-v2-"))
            .collect();
        assert_eq!(backups.len(), 1);
        assert!(backups[0].path().join("profiles/coding.json").is_file());
        assert_eq!(
            std::fs::read_to_string(v2.path().join("memory/MEMORY.md")).unwrap(),
            "remember me"
        );

        // An interrupted run resumes with only the missing rows.
        let sid = session.session_id.clone();
        store.rollback_session(&sid, 1).unwrap();
        drop(store);
        run(target.path(), args(v2.path(), false)).unwrap();
        let store = Store::open(target.path()).unwrap();
        let messages = store.list_messages_after(&sid, 0).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].content, "  done\n");

        // What was changed or added in 3.0 survives a re-run, which then
        // plans nothing and makes no new backup.
        store
            .append_message(&sid, None, "user", "more", None, &[], &[], None)
            .unwrap();
        store
            .upsert_llm_route(
                Some("v2-coding-0"),
                SOLO_USER_ID,
                "openai",
                "Kimi",
                "https://example.com/v1",
                None,
                &["k9".to_owned()],
                true,
            )
            .unwrap();
        store
            .set_profile_default_model(SOLO_USER_ID, "k9", None)
            .unwrap();
        drop(store);
        let backups = || {
            std::fs::read_dir(target.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with("backup-v2-"))
                .count()
        };
        let before = backups();
        run(target.path(), args(v2.path(), false)).unwrap();
        assert_eq!(backups(), before);
        let store = Store::open(target.path()).unwrap();
        assert_eq!(store.list_messages_after(&sid, 0).unwrap().len(), 4);
        let route = store.get_llm_route("v2-coding-0").unwrap().unwrap();
        assert_eq!(route.config.models, ["k9"]);
        let profile = store.get_profile(SOLO_USER_ID).unwrap().unwrap();
        assert_eq!(profile.default_model.as_deref(), Some("k9"));
        assert_eq!(store.list_mcp_connectors(SOLO_USER_ID).unwrap().len(), 2);
    }

    #[test]
    fn in_place_rerun_keeps_both_same_named_sessions() {
        // The root and the default profile both have `sessions/api_abc.jsonl`
        // and both land in the local profile; 3.0 also writes its own
        // transcript copies into the root `sessions/`.
        let dir = tempfile::tempdir().unwrap();
        v2_fixture(dir.path());
        write(
            &dir.path().join("sessions/api_abc.jsonl"),
            &[
                json!({"session_key": "cli:default"}).to_string(),
                json!({"role": "user", "content": "hi", "timestamp": "2026-12-01T00:00:00Z"})
                    .to_string(),
            ]
            .join("\n"),
        );
        run(dir.path(), args(dir.path(), false)).unwrap();
        run(dir.path(), args(dir.path(), false)).unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ids: Vec<_> = store
            .list_sessions(Some(SOLO_USER_ID), None, None, 100, 0)
            .unwrap()
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        let mut ids = ids;
        ids.sort();
        assert_eq!(
            ids,
            ["v2-coding-sessions_api_abc", "v2-config-sessions_api_abc"]
        );
    }

    #[test]
    fn missing_or_broken_input_fails_before_writing() {
        let target = tempfile::tempdir().unwrap();
        let missing = target.path().join("nope");
        assert!(run(target.path(), args(&missing, false)).is_err());

        let v2 = tempfile::tempdir().unwrap();
        write(&v2.path().join("config.json"), "{not json");
        let error = run(target.path(), args(v2.path(), false)).unwrap_err();
        assert!(error.to_string().contains("not valid JSON"), "{error}");

        write(
            &v2.path().join("config.json"),
            &json!({"provider": "mystery", "model": "m"}).to_string(),
        );
        let error = run(target.path(), args(v2.path(), false)).unwrap_err();
        assert!(error.to_string().contains("no base_url"), "{error}");
        assert!(!target.path().join("octos.db").exists());
    }
}

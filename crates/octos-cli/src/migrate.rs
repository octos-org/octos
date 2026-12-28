//! `octos migrate`: move a v2 data directory into the 3.0 store.
//!
//! Reads the v2 `config.json`, `profiles/<id>.json` and the per-profile JSONL
//! session files; writes LLM routes, MCP servers and sessions into
//! `octos.db`. The v2 files are read, never changed. Every target row has a
//! stable id, so a second run finds nothing left to do.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use cap_fs_ext::OpenOptionsFollowExt;
use cap_primitives::{ambient_authority, fs as cap};
use eyre::{Result, WrapErr, bail, eyre};
use octos_server::auth::SOLO_USER_ID;
use octos_server::files::{MAX_UPLOAD_BYTES, store_upload};
use octos_store::Store;
use octos_ui_protocol::{McpTransport, MediaAttachment, ToolCallRecord, UserRole};
use serde_json::Value;

/// Base URLs of the v2 provider names that speak the OpenAI wire protocol.
/// `openai`, `openai-responses`, `anthropic`, `gemini`, `vertex`,
/// `vertex-anthropic` and `oasp` need none: 3.0 knows their defaults.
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
    ("hopscotch", "https://api.hopscotchlabs.ai/v1"),
    ("martllm", "https://api.martllm.com/v1"),
    ("trustedrouter", "https://api.trustedrouter.com/v1"),
    ("scrokroad", "https://api.scrokroad.com/v1"),
    ("gaac", "https://infer.gaac.cloud/v1"),
    ("gaac-oasp", "wss://infer.gaac.cloud/v1/oasp/ws"),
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
    keychain_ref: Option<String>,
    model: String,
}

#[derive(Debug)]
struct Session {
    id: String,
    profile_id: String,
    title: String,
    root: PathBuf,
    file: PathBuf,
    rows: Vec<Row>,
    /// Rows already in the store from an earlier, interrupted run.
    stored: usize,
    /// Older 3.0 imports wrote the text but omitted the attachments.
    missing_media: Vec<(usize, String)>,
}

#[derive(Debug, Clone)]
struct Row {
    role: &'static str,
    content: String,
    reasoning: Option<String>,
    tool_calls: Vec<ToolCallRecord>,
    roots_user_turn: bool,
    media: Vec<String>,
}

#[derive(Debug)]
struct ProfileDefault {
    profile: String,
    route: String,
    model: String,
    effort: Option<String>,
}

/// Everything still to do. Built against the current store, so a finished
/// migration plans nothing.
#[derive(Debug, Default)]
struct Plan {
    users: Vec<(String, String, String, bool)>,
    routes: Vec<(String, Route)>,
    defaults: Vec<ProfileDefault>,
    mcp: Vec<(String, String, McpTransport, bool)>,
    sessions: BTreeMap<String, Session>,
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

    // Plan against a copy, so nothing touches octos.db before the person
    // confirms and the backup is taken.
    let scratch = tempfile::tempdir()?;
    set_private_dir_mode(scratch.path())?;
    for name in ["octos.db", "octos.db-wal", "master.key"] {
        let src = data_dir.join(name);
        if src.exists() {
            let dst = scratch.path().join(name);
            std::fs::copy(&src, &dst)?;
            set_private_file_mode(&dst)?;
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
        if id.contains(['/', '\\']) || Path::new(&id).file_name() != Some(id.as_ref()) {
            bail!("{} has an invalid profile id", file.display());
        }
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
            // Each named profile brings its own primary. The global pointer
            // only decides which profile shares the local user's ID.
            default: true,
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
    let name = match name.as_str() {
        "gaac_oasp" => "gaac-oasp".to_owned(),
        "gaac_http" | "gaac-http" => "gaac".to_owned(),
        _ => name,
    };
    let wire = match api_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("openai-responses" | "openai_responses" | "responses") => "openai-responses",
        Some("anthropic") => "anthropic",
        Some("gemini" | "google") => "gemini",
        Some(
            "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini",
        ) => "vertex",
        Some("vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude") => {
            "vertex-anthropic"
        }
        Some("oasp") => "oasp",
        Some(_) => "openai",
        None => match name.as_str() {
            "openai-responses" | "openai_responses" | "responses" => "openai-responses",
            "anthropic" | "claude" => "anthropic",
            "gemini" | "google" => "gemini",
            "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini"
            | "vertex_gemini" => "vertex",
            "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
                "vertex-anthropic"
            }
            "oasp" | "gaac-oasp" => "oasp",
            _ => "openai",
        },
    };
    let wire = if super::is_dedicated_env_provider(&name) {
        let expected = if name == "gaac-oasp" {
            "oasp"
        } else {
            "openai"
        };
        if api_type.is_some() && wire != expected {
            return Some(Err(eyre!("api_type conflicts with provider `{provider}`")));
        }
        name.as_str()
    } else {
        wire
    };
    let base_url = match base_url {
        Some(url) => url,
        None if matches!(
            name.as_str(),
            "openai"
                | "openai-responses"
                | "openai_responses"
                | "responses"
                | "anthropic"
                | "claude"
                | "gemini"
                | "google"
                | "vertex"
                | "vertex-ai"
                | "vertex_ai"
                | "vertexai"
                | "vertex-gemini"
                | "vertex_gemini"
                | "vertex-anthropic"
                | "vertex_anthropic"
                | "vertex-claude"
                | "vertex_claude"
                | "oasp"
        ) || matches!(wire, "oasp" | "vertex" | "vertex-anthropic") =>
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
    let mut keychain_ref = None;
    let api_key = api_key_env
        .as_deref()
        .and_then(|k| env.get(k))
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .and_then(|v| {
            if v.starts_with("keychain:") {
                keychain_ref = Some(v.to_owned());
                None
            } else {
                Some(v.to_owned())
            }
        });
    Some(Ok(Route {
        id: format!("v2-{owner}-{index}"),
        provider: wire.into(),
        label: label.unwrap_or_else(|| provider.trim().to_owned()),
        base_url,
        api_key,
        keychain_ref,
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

fn is_visible_jsonl_file(path: &Path) -> bool {
    let is_hidden = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'));
    let is_regular_file = std::fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false);
    !is_hidden && is_regular_file && path.extension().is_some_and(|ext| ext == "jsonl")
}

/// v2 session files under a data directory: flat `sessions/*.jsonl` and
/// per-user `users/<base>/sessions/*.jsonl`.
fn session_files(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.join("sessions")];
    let users = root.join("users");
    if !users.is_symlink()
        && let Ok(users) = std::fs::read_dir(users)
    {
        dirs.extend(
            users
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path().join("sessions")),
        );
    }
    let mut files: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| !dir.is_symlink())
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| is_visible_jsonl_file(p))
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
    profiles: &[Source],
) -> Result<Option<Session>> {
    let first = io::BufReader::new(
        std::fs::File::open(file).wrap_err_with(|| format!("cannot read {}", file.display()))?,
    )
    .lines()
    .find(|line| !line.as_ref().is_ok_and(|line| line.trim().is_empty()))
    .transpose()?;
    let header = first
        .map(|line| serde_json::from_str::<Value>(&line))
        .transpose()
        .wrap_err_with(|| format!("{} line 1 is not valid JSON", file.display()))?;
    let Some(session_key) = header
        .as_ref()
        .and_then(|h| h.get("session_key"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    // v2 root keys have the form <profile>:<channel>:<session>. Only
    // profiles from the trusted configuration can own this history. Inside
    // a profile directory the directory itself determines the owner.
    let profile_id = session_key
        .split_once(':')
        .filter(|(_, rest)| rest.contains(':'))
        .and_then(|(prefix, _)| profiles.iter().find(|p| p.key == prefix))
        .map_or(profile_id, |p| p.profile_id.as_str());
    let mut parts = Vec::new();
    let segments = file.with_extension("segments");
    if !segments.is_symlink()
        && let Ok(entries) = std::fs::read_dir(&segments)
    {
        let mut sealed: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| is_visible_jsonl_file(p))
            .collect();
        sealed.sort();
        parts.extend(sealed);
    }
    parts.push(file.to_path_buf());

    let mut title = None;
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
                if value.get("kind").and_then(Value::as_str) == Some("rollback") {
                    let num_turns =
                        value
                            .get("num_turns")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| {
                                eyre!(
                                    "{} line {} rollback record is missing numeric `num_turns`",
                                    part.display(),
                                    n + 1
                                )
                            })?;
                    rollback_rows(&mut rows, usize::try_from(num_turns).unwrap_or(usize::MAX));
                    continue;
                }
                bail!(
                    "{} line {} is neither a header nor a message",
                    part.display(),
                    n + 1
                );
            }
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
            .find(|r| r.roots_user_turn)
            .or_else(|| rows.iter().find(|r| r.role == "user"))
            .map(|r| r.content.trim().chars().take(60).collect())
            .unwrap_or_else(|| key.clone())
    });
    Ok(Some(Session {
        id: format!("v2-{source_key}-{key}"),
        profile_id: profile_id.to_owned(),
        title,
        root: root.to_path_buf(),
        file: file.to_path_buf(),
        rows,
        stored: 0,
        missing_media: Vec::new(),
    }))
}

/// Truncate the last `num_turns` user-initiated turns from `rows`, replaying
/// a v2 append-only `{"kind":"rollback","num_turns":N}` control marker.
fn rollback_rows(rows: &mut Vec<Row>, num_turns: usize) {
    if num_turns == 0 {
        return;
    }
    let mut remaining = num_turns;
    let mut cut = None;
    for (idx, row) in rows.iter().enumerate().rev() {
        if row.roots_user_turn {
            cut = Some(idx);
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
    }
    if let Some(idx) = cut {
        rows.truncate(idx);
    }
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
    let media: Vec<_> = array(value, "media")
        .iter()
        .filter_map(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    match value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "user" => {
            let is_peer = value.get("source").and_then(Value::as_str) == Some("workspace_peer");
            rows.push(Row {
                role: "user",
                content,
                reasoning: None,
                tool_calls: Vec::new(),
                roots_user_turn: !is_peer,
                media,
            });
        }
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
                    is_error: call
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
                .collect(),
            roots_user_turn: false,
            media,
        }),
        "tool" => {
            let id = text(value, "tool_call_id").unwrap_or_default();
            let is_error = value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            for assistant in rows.iter_mut().rev().take_while(|r| !r.roots_user_turn) {
                if let Some(call) = assistant
                    .tool_calls
                    .iter_mut()
                    .find(|c| c.tool_call_id == id)
                {
                    assistant.media.extend(media);
                    call.output = Some(content);
                    call.is_error = is_error;
                    return;
                }
            }
            // An older segment may be missing. Keep orphaned attachments
            // in history without attributing them to an unrelated call.
            if !media.is_empty() {
                rows.push(Row {
                    role: "tool",
                    content,
                    reasoning: None,
                    tool_calls: Vec::new(),
                    roots_user_turn: false,
                    media,
                });
            }
        }
        _ => {}
    }
}

fn plan_user(
    plan: &mut Plan,
    store: &Store,
    id: &str,
    email: &str,
    name: &str,
    admin: bool,
) -> Result<()> {
    if !plan.users.iter().any(|(u, ..)| u == id)
        && (store.get_user(id)?.is_none() || store.get_profile(id)?.is_none())
    {
        let email = if store
            .get_user_by_email(email)?
            .is_some_and(|other| other.id != id)
            || plan
                .users
                .iter()
                .any(|(_, e, ..)| e.eq_ignore_ascii_case(email))
        {
            format!("{id}@octos.local")
        } else {
            email.to_owned()
        };
        plan.users
            .push((id.to_owned(), email, name.to_owned(), admin));
    }
    Ok(())
}

/// A transcript is not authority to read arbitrary paths. Only regular files
/// below its own v2 media directory may become downloadable 3.0 uploads.
fn media_file(root: &Path, transcript: &Path, reference: &str) -> Option<std::fs::File> {
    let base = transcript.parent()?.parent()?;
    let path = Path::new(reference);
    let relative = if path.is_absolute() {
        path.strip_prefix(base.join("media")).ok()?
    } else {
        path.strip_prefix("media").ok()?
    };
    // Keep each lookup relative to an open directory. A path swapped
    // between discovery and import cannot redirect the read outside it.
    let mut dir = cap::open_ambient_dir(root, ambient_authority()).ok()?;
    let subdir = base
        .strip_prefix(root)
        .ok()?
        .join("media")
        .join(relative.parent()?);
    for part in subdir.components() {
        let std::path::Component::Normal(name) = part else {
            return None;
        };
        dir = cap::open_dir_nofollow(&dir, Path::new(name)).ok()?;
    }
    let name = Path::new(relative.file_name()?);
    let meta = cap::stat(&dir, name, cap::FollowSymlinks::No).ok()?;
    if !meta.is_file() || meta.len() > MAX_UPLOAD_BYTES as u64 {
        return None;
    }
    let mut options = cap::OpenOptions::new();
    options.read(true).follow(cap::FollowSymlinks::No);
    #[cfg(unix)]
    cap::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = cap::open(&dir, name, &options).ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn import_media(store: &Store, session: &Session, row: &Row) -> Result<Vec<MediaAttachment>> {
    row.media
        .iter()
        .map(|reference| {
            let name = reference.rsplit(['/', '\\']).next().unwrap_or(reference);
            let Some(file) = media_file(&session.root, &session.file, reference) else {
                return Ok(MediaAttachment {
                    handle: format!("v2-ref:{reference}"),
                    filename: name.to_owned(),
                    mime_type: None,
                    size_bytes: None,
                });
            };
            let mut bytes = Vec::new();
            file.take(MAX_UPLOAD_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_UPLOAD_BYTES {
                bail!("attachment grew beyond the upload limit during migration");
            }
            store_upload(
                &store.uploads_dir(),
                &session.profile_id,
                name,
                None,
                &bytes,
            )
        })
        .collect()
}

/// Return whether this directory has v2 history for its default owner.
fn plan_sessions(
    store: &Store,
    plan: &mut Plan,
    root: &Path,
    key: &str,
    id: &str,
    profiles: &[Source],
) -> Result<bool> {
    let mut needs_owner = false;
    for file in session_files(root) {
        let Some(mut session) = read_session(&file, key, id, root, profiles)? else {
            continue;
        };
        needs_owner |= session.profile_id == id;
        if let Some(other) = plan.sessions.get(&session.id) {
            bail!(
                "{} and {} map to the same session id {}",
                other.file.display(),
                file.display(),
                session.id
            );
        }
        if let Some(existing) = store.get_session(&session.id)? {
            if existing.owner_user_id != session.profile_id
                || existing.profile_id != session.profile_id
            {
                bail!("{} belongs to a different profile", session.id);
            }
            // A later 3.0 continuation is never part of the import.
            session.stored = existing.message_count.min(session.rows.len());
            if session.rows[..session.stored]
                .iter()
                .any(|r| !r.media.is_empty())
            {
                let messages = store.list_messages_after(&session.id, 0)?;
                for (index, (row, msg)) in session.rows.iter().zip(messages).enumerate() {
                    if !row.media.is_empty()
                        && msg.media.is_empty()
                        && msg.role == row.role
                        && msg.content == row.content
                    {
                        session.missing_media.push((index, msg.id));
                    }
                }
            }
        }
        if session.stored == session.rows.len() && session.missing_media.is_empty() {
            continue;
        }
        let mut copies = 0;
        let mut references = 0;
        for row in session.rows[session.stored..]
            .iter()
            .chain(session.missing_media.iter().map(|(i, _)| &session.rows[*i]))
        {
            for reference in &row.media {
                if media_file(root, &file, reference).is_some() {
                    copies += 1;
                } else {
                    references += 1;
                }
            }
        }
        if copies + references > 0 {
            plan.notes.push(format!(
                "{}: {copies} media file(s) to copy, {references} reference(s) only (external, missing, unreadable, linked or over 50 MiB).",
                file.display()
            ));
        }
        plan.sessions.insert(session.id.clone(), session);
    }
    Ok(needs_owner)
}

fn plan(store: &Store, from: &Path, data_dir: &Path, sources: Vec<Source>) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut seen_roots = std::collections::HashSet::new();
    for source in &sources {
        let id = &source.profile_id;
        plan_user(
            &mut plan,
            store,
            id,
            &source.email,
            &source.name,
            source.admin,
        )?;
        let stored = store.list_llm_routes(id)?;
        let selected = stored.iter().find(|r| r.config.is_default);
        for route in &source.routes {
            if stored.iter().any(|r| r.config.id == route.id) {
                continue;
            }
            plan.routes.push((id.clone(), route.clone()));
            if let Some(ref kc) = route.keychain_ref {
                plan.notes.push(format!(
                    "Route `{}` ({}) references a v2 keychain secret (`{kc}`), which was skipped; re-enter the API key in 3.0 settings or export OCTOS_API_KEY before `octos chat`.",
                    route.label, route.model
                ));
            } else if route.api_key.is_none() {
                plan.notes.push(format!(
                    "Route `{}` ({}) has no stored key: export OCTOS_API_KEY or the provider's standard key variable before `octos chat`.",
                    route.label, route.model
                ));
            }
        }
        // Old imports left non-local profiles with no default. Select the
        // original primary only when the user hasn't changed the route or model.
        if let Some(primary) = source.routes.first().filter(|_| source.default)
            && selected.is_none_or(|s| s.config.id == primary.id)
            && !plan.defaults.iter().any(|d| d.profile == *id)
            && store
                .get_profile(id)?
                .is_none_or(|p| p.default_model.is_none())
            && stored
                .iter()
                .find(|r| r.config.id == primary.id)
                .is_none_or(|r| {
                    r.config.provider == primary.provider
                        && r.config.base_url == primary.base_url
                        && r.config.models == std::slice::from_ref(&primary.model)
                })
        {
            plan.defaults.push(ProfileDefault {
                profile: id.clone(),
                route: primary.id.clone(),
                model: primary.model.clone(),
                effort: source.effort.clone(),
            });
        }
        for (name, transport, enabled) in &source.mcp {
            if store.find_mcp_connector_by_id_or_name(id, name)?.is_none()
                && !plan.mcp.iter().any(|(p, n, ..)| p == id && n == name)
            {
                plan.mcp
                    .push((id.clone(), name.clone(), transport.clone(), *enabled));
            }
        }
        if source.sessions_root.is_dir() && seen_roots.insert(source.sessions_root.canonicalize()?)
        {
            let profiles = if source.file == from.join("config.json") {
                sources.as_slice()
            } else {
                &[]
            };
            plan_sessions(
                store,
                &mut plan,
                &source.sessions_root,
                &source.key,
                id,
                profiles,
            )?;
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

    // The CLI could write root transcripts without ever creating config.json.
    // An explicit profile data_dir takes precedence over the implicit owner.
    if !seen_roots.contains(&from.canonicalize()?) {
        if plan_sessions(store, &mut plan, from, "config", SOLO_USER_ID, &sources)? {
            plan_user(
                &mut plan,
                store,
                SOLO_USER_ID,
                "local@octos.local",
                "Local Owner",
                true,
            )?;
        } else if sources.is_empty() {
            bail!(
                "{} has no v2 configuration or sessions to migrate",
                from.display()
            );
        }
    }

    // v2 and 3.0 share the `<data_dir>/memory/` layout (MEMORY.md, bank/, staging/, usage.json)
    // and `<data_dir>/recall.redb`. When migrating into a separate directory, copy the full
    // memory tree and recall store (skipping symlinks); in-place upgrades keep them as-is.
    if from != data_dir {
        let memory_dir = from.join("memory");
        if let Ok(meta) = std::fs::symlink_metadata(&memory_dir) {
            if meta.file_type().is_symlink() {
                plan.notes.push(format!(
                    "Skipping symlink {}: symlinks are not copied.",
                    memory_dir.display()
                ));
            } else if meta.is_dir() && !data_dir.join("memory").exists() {
                collect_symlink_notes(&memory_dir, &mut plan.notes)?;
                plan.copies.push((memory_dir, data_dir.join("memory")));
            }
        }
        let recall_db = from.join("recall.redb");
        if let Ok(meta) = std::fs::symlink_metadata(&recall_db) {
            if meta.file_type().is_symlink() {
                plan.notes.push(format!(
                    "Skipping symlink {}: symlinks are not copied.",
                    recall_db.display()
                ));
            } else if meta.is_file() && !data_dir.join("recall.redb").exists() {
                plan.copies.push((recall_db, data_dir.join("recall.redb")));
            }
        }
    }
    if from != data_dir
        && let Ok(skills) = std::fs::read_dir(from.join("skills"))
    {
        let mut entries: Vec<PathBuf> = skills.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for skill in entries {
            let Ok(meta) = std::fs::symlink_metadata(&skill) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                plan.notes.push(format!(
                    "Skipping symlink {}: symlinks are not copied.",
                    skill.display()
                ));
                continue;
            }
            let target = data_dir
                .join("skills")
                .join(skill.file_name().unwrap_or_default());
            if meta.is_dir() && !target.exists() {
                collect_symlink_notes(&skill, &mut plan.notes)?;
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
    for (profile, route) in &plan.routes {
        println!("  model route   {profile}: {} {}", route.label, route.model);
    }
    for d in &plan.defaults {
        println!("  default model {}: {} ({})", d.profile, d.model, d.route);
    }
    for (profile, name, ..) in &plan.mcp {
        println!("  mcp server    {profile}: {name}");
    }
    for session in plan.sessions.values() {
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

fn set_private_dir_mode(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .wrap_err_with(|| format!("cannot set permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn set_private_file_mode(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .wrap_err_with(|| format!("cannot set permissions on {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn create_unique_backup_dir(data_dir: &Path) -> Result<PathBuf> {
    octos_store::ensure_private_dir(data_dir)?;
    let stamp = octos_store::ms_to_utc(octos_store::now_ms()).format("%Y%m%dT%H%M%SZ");
    for suffix in 0usize.. {
        let name = if suffix == 0 {
            format!("backup-v2-{stamp}")
        } else {
            format!("backup-v2-{stamp}-{suffix}")
        };
        let candidate = data_dir.join(name);
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                set_private_dir_mode(&candidate)?;
                let profiles_dir = candidate.join("profiles");
                std::fs::create_dir(&profiles_dir)?;
                set_private_dir_mode(&profiles_dir)?;
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!("cannot create backup directory {}", candidate.display())
                });
            }
        }
    }
    unreachable!()
}

/// Copies the v2 configuration files and the current octos.db aside. Session
/// files are only read, so they stay where they are.
fn backup(from: &Path, data_dir: &Path) -> Result<PathBuf> {
    let dir = create_unique_backup_dir(data_dir)?;
    let mut files = vec![
        (from.join("config.json"), dir.join("config.json")),
        (data_dir.join("octos.db"), dir.join("octos.db")),
        (data_dir.join("octos.db-wal"), dir.join("octos.db-wal")),
        (data_dir.join("master.key"), dir.join("master.key")),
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
            set_private_file_mode(&dst)?;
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
    for (profile, route) in &plan.routes {
        store.upsert_llm_route(
            Some(&route.id),
            profile,
            &route.provider,
            &route.label,
            &route.base_url,
            route.api_key.as_deref(),
            std::slice::from_ref(&route.model),
            false,
        )?;
    }
    for d in &plan.defaults {
        if !store.select_llm_route(&d.route, &d.profile)? {
            bail!("missing primary route {}", d.route);
        }
        store.set_profile_default_model(&d.profile, &d.model, d.effort.as_deref())?;
    }
    for (profile, name, transport, enabled) in &plan.mcp {
        store.create_mcp_connector(profile, name, transport, *enabled)?;
    }
    for session in plan.sessions.into_values() {
        let workspace = store.personal_workspace_dir(&session.profile_id)?;
        if !workspace.exists() {
            octos_store::ensure_private_dir(&workspace)?;
        }
        store.open_or_create_session(
            Some(&session.id),
            &session.profile_id,
            &session.profile_id,
            &workspace.to_string_lossy(),
            None,
            Some(&session.title),
        )?;
        if !session.missing_media.is_empty() {
            let mut updates = Vec::new();
            for (index, id) in &session.missing_media {
                updates.push((
                    id.as_str(),
                    import_media(store, &session, &session.rows[*index])?,
                ));
            }
            store.restore_message_media(&session.id, &updates)?;
        }
        for row in &session.rows[session.stored..] {
            store.append_message(
                &session.id,
                None,
                row.role,
                &row.content,
                row.reasoning.as_deref(),
                &row.tool_calls,
                &import_media(store, &session, row)?,
                None,
            )?;
        }
    }
    let mut copy_notes = Vec::new();
    for (src, dst) in &plan.copies {
        copy_tree(src, dst, &mut copy_notes)?;
    }
    for note in copy_notes {
        if !plan.notes.contains(&note) {
            println!("note: {note}");
        }
    }
    Ok(())
}

fn collect_symlink_notes(src: &Path, notes: &mut Vec<String>) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .wrap_err_with(|| format!("cannot inspect {}", src.display()))?;
    if meta.file_type().is_symlink() {
        notes.push(format!(
            "Skipping symlink {}: symlinks are not copied.",
            src.display()
        ));
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(src)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        entries.sort();
        for path in entries {
            collect_symlink_notes(&path, notes)?;
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path, notes: &mut Vec<String>) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .wrap_err_with(|| format!("cannot inspect {}", src.display()))?;
    if meta.file_type().is_symlink() {
        notes.push(format!(
            "Skipping symlink {}: symlinks are not copied.",
            src.display()
        ));
        return Ok(());
    }
    if meta.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let path = entry?.path();
        copy_tree(
            &path,
            &dst.join(path.file_name().unwrap_or_default()),
            notes,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn migration_preserves_dedicated_routes() {
        for (provider, api) in [
            ("gaac", Some("openai")),
            ("gaac-oasp", None),
            ("gaac-oasp", Some("oasp")),
            ("trustedrouter", None),
            ("scrokroad", None),
        ] {
            let r = route(
                "test",
                0,
                provider,
                "model",
                None,
                api.map(String::from),
                None,
                None,
                &HashMap::new(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(r.provider, provider);
            assert_eq!(r.base_url, super::super::parse_protocol(provider).1);
        }
        assert!(
            route(
                "test",
                0,
                "gaac",
                "model",
                None,
                Some("oasp".into()),
                None,
                None,
                &HashMap::new()
            )
            .unwrap()
            .is_err()
        );
    }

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
        write(
            &dir.join("memory/bank/alice.md"),
            "# Alice\nCore maintainer.",
        );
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
        let ops_routes = store.list_llm_routes("ops").unwrap();
        assert_eq!(ops_routes.len(), 2);
        assert_eq!(ops_routes[0].config.id, "v2-ops-0");
        assert!(ops_routes[0].config.is_default);
        let ops = store.get_profile("ops").unwrap().unwrap();
        assert_eq!(ops.default_model.as_deref(), Some("k3"));
        assert_eq!(ops.default_effort.as_deref(), Some("high"));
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
            std::fs::read_to_string(target.path().join("memory/MEMORY.md")).unwrap(),
            "remember me"
        );
        assert_eq!(
            std::fs::read_to_string(target.path().join("memory/bank/alice.md")).unwrap(),
            "# Alice\nCore maintainer."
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
    fn repairs_an_unselected_profile_without_replacing_a_new_choice() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        v2_fixture(v2.path());
        std::fs::remove_file(v2.path().join("default-profile")).unwrap();
        std::fs::remove_file(v2.path().join("config.json")).unwrap();
        let store = Store::open(target.path()).unwrap();
        let mut old = read_sources(v2.path()).unwrap();
        for source in &mut old {
            source.default = false;
        }
        let initial = plan(&store, v2.path(), target.path(), old).unwrap();
        apply(&store, initial).unwrap();
        assert!(store.select_llm_route("v2-ops-1", "ops").unwrap());
        drop(store);

        run(target.path(), args(v2.path(), false)).unwrap();
        let store = Store::open(target.path()).unwrap();
        let routes = store.list_llm_routes("coding").unwrap();
        assert_eq!(routes[0].config.id, "v2-coding-0");
        assert!(routes[0].config.is_default);
        let profile = store.get_profile("coding").unwrap().unwrap();
        assert_eq!(profile.default_model.as_deref(), Some("k2"));
        assert_eq!(
            store.list_llm_routes("ops").unwrap()[0].config.id,
            "v2-ops-1"
        );
        assert!(
            store
                .get_profile("ops")
                .unwrap()
                .unwrap()
                .default_model
                .is_none()
        );
        let repeat = plan(
            &store,
            v2.path(),
            target.path(),
            read_sources(v2.path()).unwrap(),
        )
        .unwrap();
        assert!(repeat.is_empty());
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
    fn root_history_without_config_respects_profiles_and_media_ownership() {
        let v2 = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let root = v2.path();
        write(&root.join("profiles/alice.json"), r#"{"id":"alice"}"#);
        write(&root.join("users/a/media/chart.txt"), "chart");
        write(
            &root.join("users/a/sessions/report.jsonl"),
            concat!(
                "{\"session_key\":\"alice:cli:report\"}\n",
                "{\"role\":\"user\",\"content\":\"read\",\"media\":[\"media/chart.txt\"]}\n",
                "{\"role\":\"assistant\",\"tool_calls\":[{\"id\":\"t\",\"name\":\"read\"}]}\n",
                "{\"role\":\"tool\",\"tool_call_id\":\"t\",\"media\":[\"media/../secret.txt\",\"media/gone.txt\"]}\n",
            ),
        );
        write(&root.join("users/a/secret.txt"), "do not upload");
        write(
            &root.join("sessions/mirror.jsonl"),
            r#"{"role":"user","content":"3.0"}"#,
        );
        run(dest.path(), args(root, false)).unwrap();
        run(dest.path(), args(root, false)).unwrap();
        let store = Store::open(dest.path()).unwrap();
        assert!(store.get_user(SOLO_USER_ID).unwrap().is_none());
        let sessions = store
            .list_sessions(Some("alice"), None, None, 10, 0)
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            Path::new(&sessions[0].workspace_root),
            dest.path().join("workspaces/alice")
        );
        let messages = store
            .list_messages_after(&sessions[0].session_id, 0)
            .unwrap();
        assert_eq!(messages.len(), 2);
        let handle = &messages[0].media[0].handle;
        let resolve = |owner, handle| {
            octos_server::files::resolve_upload_handle(&store.uploads_dir(), owner, false, handle)
        };
        assert_eq!(
            std::fs::read_to_string(resolve("alice", handle).unwrap()).unwrap(),
            "chart"
        );
        assert!(resolve("bob", handle).is_err());
        assert_eq!(messages[1].media.len(), 2);
        for file in &messages[1].media {
            assert!(file.handle.starts_with("v2-ref:"));
            assert!(resolve("alice", &file.handle).is_err());
        }
    }

    #[test]
    fn restores_omitted_media_without_replaying_text_or_overwriting_a_continuation() {
        let v2 = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let file = v2.path().join("sessions/only.jsonl");
        let rows = |media: &[&str]| {
            format!(
                "{}\n{}",
                json!({"session_key":"cli:only"}),
                json!({"role":"user","content":"question","media":media})
            )
        };
        write(&file, &rows(&[]));
        run(dest.path(), args(v2.path(), false)).unwrap();
        let id = "v2-config-sessions_only";
        let store = Store::open(dest.path()).unwrap();
        store
            .append_message(id, None, "assistant", "new", None, &[], &[], None)
            .unwrap();
        drop(store);
        write(&file, &rows(&["/unavailable/a.pdf"]));
        run(dest.path(), args(v2.path(), false)).unwrap();
        run(dest.path(), args(v2.path(), false)).unwrap();
        let store = Store::open(dest.path()).unwrap();
        let messages = store.list_messages_after(id, 0).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].media[0].handle, "v2-ref:/unavailable/a.pdf");
        assert_eq!(messages[1].content, "new");
        let mirror =
            std::fs::read_to_string(dest.path().join("sessions").join(format!("{id}.jsonl")))
                .unwrap();
        assert_eq!(mirror.lines().count(), 2);
        assert!(mirror.contains("v2-ref:/unavailable/a.pdf"));
    }

    #[cfg(unix)]
    #[test]
    fn legacy_media_cannot_escape_through_a_link_or_profile_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("secret"), "private");
        std::fs::create_dir(root.join("media")).unwrap();
        std::os::unix::fs::symlink(root, root.join("media/subdir")).unwrap();
        assert!(media_file(root, &root.join("sessions/a.jsonl"), "media/subdir/secret").is_none());
        let media = root.join("media/report.txt");
        write(&media, "original");
        let mut opened = media_file(
            root,
            &root.join("sessions/a.jsonl"),
            media.to_str().unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&media).unwrap();
        std::os::unix::fs::symlink(root.join("secret"), &media).unwrap();
        let mut text = String::new();
        opened.read_to_string(&mut text).unwrap();
        assert_eq!(text, "original");
        assert!(media_file(root, &root.join("sessions/a.jsonl"), "media/report.txt").is_none());
        write(&root.join("profiles/unsafe.json"), r#"{"id":"../outside"}"#);
        assert!(read_sources(root).is_err());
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

    #[test]
    fn migrates_v2_rollback_lines_and_preserves_tool_is_error() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        write(
            &v2.path().join("config.json"),
            &json!({"provider": "hopscotch", "model": "z-ai/glm-5.3",
                "fallback_models": [{"provider":"martllm", "model":"z-ai/glm-5.3"}]})
            .to_string(),
        );
        let ts = "2026-12-01T00:00:00Z";
        write(
            &v2.path().join("sessions/rb.jsonl"),
            &[
                json!({"schema_version": 2, "session_key": "cli:rb", "title": "Rollback test"})
                    .to_string(),
                json!({"role": "user", "content": "turn 1", "timestamp": ts}).to_string(),
                json!({"role": "assistant", "content": "reply 1", "timestamp": ts}).to_string(),
                json!({"role": "user", "content": "mistake turn", "timestamp": ts}).to_string(),
                json!({"role": "assistant", "content": "bad reply", "timestamp": ts}).to_string(),
                json!({"kind": "rollback", "num_turns": 1, "at": ts}).to_string(),
                json!({"role": "user", "content": "turn 2", "timestamp": ts}).to_string(),
                json!({
                    "role": "assistant",
                    "content": "",
                    "timestamp": ts,
                    "tool_calls": [{"id": "c_err", "name": "shell", "arguments": {"cmd": "false"}}]
                })
                .to_string(),
                json!({
                    "role": "tool",
                    "content": "exit status 1",
                    "tool_call_id": "c_err",
                    "is_error": true,
                    "timestamp": ts
                })
                .to_string(),
                json!({"role": "assistant", "content": "recovered", "timestamp": ts}).to_string(),
            ]
            .join("\n"),
        );

        run(target.path(), args(v2.path(), false)).unwrap();

        let store = Store::open(target.path()).unwrap();
        let route = store.get_llm_route("v2-config-0").unwrap().unwrap();
        assert_eq!(route.config.base_url, "https://api.hopscotchlabs.ai/v1");
        let backup = store.get_llm_route("v2-config-1").unwrap().unwrap();
        assert_eq!(backup.config.base_url, "https://api.martllm.com/v1");

        let msgs = store
            .list_messages_after("v2-config-sessions_rb", 0)
            .unwrap();
        let contents: Vec<&str> = msgs.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, ["turn 1", "reply 1", "turn 2", "", "recovered"]);
        assert_eq!(
            msgs[3].tool_calls[0].output.as_deref(),
            Some("exit status 1")
        );
        assert!(msgs[3].tool_calls[0].is_error);
    }

    #[test]
    fn ignores_non_jsonl_hidden_and_dir_entries_in_segments() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        write(
            &v2.path().join("config.json"),
            &json!({"provider": "openai", "model": "gpt-4o"}).to_string(),
        );
        let header = json!({"schema_version": 2, "session_key": "cli:seg"}).to_string();
        let ts = "2026-12-01T00:00:00Z";
        write(
            &v2.path().join("sessions/seg.segments/.DS_Store"),
            "not valid json at all",
        );
        write(
            &v2.path().join("sessions/seg.segments/.hidden.jsonl"),
            "{broken",
        );
        std::fs::create_dir_all(v2.path().join("sessions/seg.segments/nested.jsonl")).unwrap();
        write(
            &v2.path().join("sessions/seg.segments/000001.jsonl"),
            &[
                header.clone(),
                json!({"role": "user", "content": "from segment", "timestamp": ts}).to_string(),
            ]
            .join("\n"),
        );
        write(
            &v2.path().join("sessions/seg.jsonl"),
            &[
                header,
                json!({"role": "assistant", "content": "from live", "timestamp": ts}).to_string(),
            ]
            .join("\n"),
        );

        run(target.path(), args(v2.path(), false)).unwrap();

        let store = Store::open(target.path()).unwrap();
        let msgs = store
            .list_messages_after("v2-config-sessions_seg", 0)
            .unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "from segment");
        assert_eq!(msgs[1].content, "from live");
    }

    #[test]
    fn skips_keychain_sentinel_and_records_warning_note() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        write(
            &v2.path().join("profiles/coding.json"),
            &json!({
                "id": "coding",
                "name": "Coding",
                "config": {
                    "llm": {
                        "primary": {
                            "family_id": "openai",
                            "model_id": "gpt-4o",
                            "route": {"label": "OpenAI", "api_key_env": "OPENAI_API_KEY"}
                        }
                    },
                    "env_vars": {"OPENAI_API_KEY": "keychain:openai"}
                }
            })
            .to_string(),
        );
        write(&v2.path().join("default-profile"), "coding\n");

        let sources = read_sources(v2.path()).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let planned = plan(
            &Store::open(scratch.path()).unwrap(),
            v2.path(),
            target.path(),
            sources,
        )
        .unwrap();
        assert_eq!(planned.routes.len(), 1);
        assert_eq!(planned.routes[0].1.api_key, None);
        assert!(
            planned
                .notes
                .iter()
                .any(|n| n.contains("keychain") && n.contains("keychain:openai")),
            "expected keychain skip warning in notes, got: {:?}",
            planned.notes
        );

        run(target.path(), args(v2.path(), false)).unwrap();
        let store = Store::open(target.path()).unwrap();
        let route = store.get_llm_route("v2-coding-0").unwrap().unwrap();
        assert_eq!(route.api_key, None);
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_in_skills_dir_without_following() {
        use std::os::unix::fs::symlink;

        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(&outside.path().join("secret.txt"), "host-secret");
        write(
            &v2.path().join("config.json"),
            &json!({"provider": "openai", "model": "gpt-4o"}).to_string(),
        );
        write(&v2.path().join("skills/review/SKILL.md"), "safe skill");
        symlink(outside.path(), v2.path().join("skills/linked_dir")).unwrap();
        symlink(
            outside.path().join("secret.txt"),
            v2.path().join("skills/review/escape.txt"),
        )
        .unwrap();
        symlink("..", v2.path().join("skills/review/cycle")).unwrap();

        let sources = read_sources(v2.path()).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let planned = plan(
            &Store::open(scratch.path()).unwrap(),
            v2.path(),
            target.path(),
            sources,
        )
        .unwrap();
        assert!(
            planned.notes.iter().any(|n| n.contains("linked_dir")),
            "expected note for top-level symlink, got {:?}",
            planned.notes
        );
        assert!(
            planned.notes.iter().any(|n| n.contains("escape.txt")),
            "expected note for nested symlink, got {:?}",
            planned.notes
        );
        assert!(
            planned.notes.iter().any(|n| n.contains("cycle")),
            "expected note for cyclic symlink, got {:?}",
            planned.notes
        );

        run(target.path(), args(v2.path(), false)).unwrap();
        assert!(target.path().join("skills/review/SKILL.md").is_file());
        assert!(!target.path().join("skills/linked_dir").exists());
        assert!(!target.path().join("skills/review/escape.txt").exists());
        assert!(!target.path().join("skills/review/cycle").exists());
    }

    #[test]
    fn backup_avoids_collisions_and_restricts_permissions() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        v2_fixture(v2.path());
        let _store = Store::open(target.path()).unwrap();

        let b1 = backup(v2.path(), target.path()).unwrap();
        let b2 = backup(v2.path(), target.path()).unwrap();
        assert_ne!(b1, b2);
        assert!(b1.join("config.json").is_file());
        assert!(b2.join("config.json").is_file());
        assert!(b2.join("profiles/coding.json").is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&b1), 0o700);
            assert_eq!(mode(&b1.join("profiles")), 0o700);
            assert_eq!(mode(&b1.join("config.json")), 0o600);
            assert_eq!(mode(&b1.join("profiles/coding.json")), 0o600);
            assert_eq!(mode(&b1.join("octos.db")), 0o600);
            if std::env::var_os(octos_store::crypto::ENV_MASTER_KEY).is_none_or(|v| v.is_empty()) {
                assert_eq!(mode(&b1.join("master.key")), 0o600);
            }
        }
    }

    #[test]
    fn preserves_openai_responses_api_type_during_migration() {
        for api_type in ["responses", "openai-responses", "openai_responses"] {
            let v2 = tempfile::tempdir().unwrap();
            let target = tempfile::tempdir().unwrap();
            write(
                &v2.path().join("config.json"),
                &json!({
                    "provider": "openai",
                    "api_type": api_type,
                    "model": "gpt-5"
                })
                .to_string(),
            );
            run(target.path(), args(v2.path(), false)).unwrap();
            let store = Store::open(target.path()).unwrap();
            let route = store.get_llm_route("v2-config-0").unwrap().unwrap();
            assert_eq!(
                route.config.provider, "openai-responses",
                "api_type={api_type}"
            );
            assert_eq!(route.config.base_url, "");
        }
    }

    #[test]
    fn preserves_v2_vertex_and_vertex_anthropic_routes() {
        let v2 = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        write(
            &v2.path().join("config.json"),
            &json!({
                "provider": "vertex",
                "model": "gemini-2.5-pro",
                "api_key_env": "VERTEX_SA_JSON",
                "env_vars": {
                    "VERTEX_SA_JSON": "{\"project_id\":\"p\",\"client_email\":\"a@b\",\"private_key\":\"k\"}"
                },
                "fallback_models": [
                    {"provider": "vertex-ai", "model": "gemini-2.5-flash"},
                    {
                        "provider": "vertex-anthropic",
                        "model": "claude-sonnet-4-5@20250929",
                        "base_url": "https://us-east5-aiplatform.googleapis.com"
                    }
                ]
            })
            .to_string(),
        );

        run(target.path(), args(v2.path(), false)).unwrap();

        let store = Store::open(target.path()).unwrap();
        let r0 = store.get_llm_route("v2-config-0").unwrap().unwrap();
        assert_eq!(r0.config.provider, "vertex");
        assert_eq!(r0.config.base_url, "");
        assert_eq!(r0.config.models, ["gemini-2.5-pro"]);
        assert!(r0.api_key.as_deref().unwrap().contains("\"project_id\""));

        let r1 = store.get_llm_route("v2-config-1").unwrap().unwrap();
        assert_eq!(r1.config.provider, "vertex");
        assert_eq!(r1.config.base_url, "");

        let r2 = store.get_llm_route("v2-config-2").unwrap().unwrap();
        assert_eq!(r2.config.provider, "vertex-anthropic");
        assert_eq!(
            r2.config.base_url,
            "https://us-east5-aiplatform.googleapis.com"
        );
        assert_eq!(r2.config.models, ["claude-sonnet-4-5@20250929"]);
    }
}

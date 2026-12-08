//! Init command: create config.json interactively in the resolved octos home.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use colored::Colorize;
use eyre::{Result, WrapErr, eyre};
use serde_json::{Value, json};

use super::Executable;

/// Known providers with their default env var and base URL.
/// Ordered by general popularity / accessibility.
struct ProviderInfo {
    name: &'static str,
    display: &'static str,
    api_key_env: &'static str,
    base_url: Option<&'static str>,
    api_type: Option<&'static str>,
    api_types: &'static [ApiTypeOption],
}

const CUSTOM_PROVIDER_NAME: &str = "custom";
const CUSTOM_API_KEY_ENV: &str = "CUSTOM_API_KEY";
const MODEL_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApiTypeOption {
    value: Option<&'static str>,
    display: &'static str,
    description: &'static str,
    base_url: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApiTypeSelection {
    api_type: Option<&'static str>,
    base_url: Option<&'static str>,
}

const MINIMAX_ANTHROPIC_OPTION: ApiTypeOption = ApiTypeOption {
    value: Some("anthropic"),
    display: "Anthropic",
    description: "Messages API (required for sk-cp- Coding-plan keys)",
    base_url: Some("https://api.minimaxi.com/anthropic"),
};

const MINIMAX_API_TYPES: &[ApiTypeOption] = &[
    ApiTypeOption {
        value: None,
        display: "OpenAI",
        description: "Chat Completions API",
        base_url: Some("https://api.minimax.io/v1"),
    },
    MINIMAX_ANTHROPIC_OPTION,
];

const MINIMAX_CN_API_TYPES: &[ApiTypeOption] = &[
    ApiTypeOption {
        value: None,
        display: "OpenAI",
        description: "Chat Completions API",
        base_url: Some("https://api.minimaxi.com/v1"),
    },
    MINIMAX_ANTHROPIC_OPTION,
];

const PROVIDERS: &[ProviderInfo] = &[
    ProviderInfo {
        name: "openai",
        display: "OpenAI (GPT-4o)",
        api_key_env: "OPENAI_API_KEY",
        base_url: None,
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "anthropic",
        display: "Anthropic (Claude)",
        api_key_env: "ANTHROPIC_API_KEY",
        base_url: None,
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "gemini",
        display: "Google Gemini",
        api_key_env: "GEMINI_API_KEY",
        base_url: None,
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "deepseek",
        display: "DeepSeek",
        api_key_env: "DEEPSEEK_API_KEY",
        base_url: Some("https://api.deepseek.com/v1"),
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "moonshot",
        display: "Moonshot (Kimi)",
        api_key_env: "KIMI_API_KEY",
        base_url: Some("https://api.moonshot.ai/v1"),
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "dashscope",
        display: "Dashscope (Qwen)",
        api_key_env: "DASHSCOPE_API_KEY",
        base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        api_type: None,
        api_types: &[],
    },
    ProviderInfo {
        name: "minimax",
        display: "MiniMax",
        api_key_env: "MINIMAX_API_KEY",
        base_url: Some("https://api.minimax.io/v1"),
        api_type: None,
        api_types: MINIMAX_API_TYPES,
    },
    // OpenAI-compatible root: the only Z.AI root that reports its implicit
    // prompt cache. The Anthropic-compatible `/api/anthropic` root accepts
    // `cache_control` and ignores it (cache_read 0 on every request), so an
    // agent loop there re-bills its whole context each iteration.
    ProviderInfo {
        name: "zai",
        display: "Z.AI (GLM)",
        api_key_env: "ZAI_API_KEY",
        base_url: Some("https://api.z.ai/api/paas/v4"),
        api_type: None,
        api_types: &[],
    },
    // Region variant of the `minimax` preset: MiniMax Token-plan keys are
    // issued by the China platform and 401 against the international site
    // (octos#2125). Appended last so every existing preset index keeps its
    // number; only the trailing Custom entry (always `PROVIDERS.len() + 1`)
    // moves.
    ProviderInfo {
        name: "minimax-cn",
        display: "MiniMax China (Token Plan)",
        api_key_env: "MINIMAX_CN_API_KEY",
        base_url: Some("https://api.minimaxi.com/v1"),
        api_type: None,
        api_types: MINIMAX_CN_API_TYPES,
    },
];

fn default_api_type_selection(info: &ProviderInfo) -> ApiTypeSelection {
    ApiTypeSelection {
        api_type: info.api_type,
        base_url: info.base_url,
    }
}

fn select_api_type(info: &ProviderInfo, raw_input: &str) -> ApiTypeSelection {
    if info.api_types.is_empty() {
        return default_api_type_selection(info);
    }

    let selected = if raw_input.trim().is_empty() {
        0
    } else {
        match raw_input.trim().parse::<usize>() {
            Ok(n) if n >= 1 && n <= info.api_types.len() => n - 1,
            _ => 0,
        }
    };

    let option = info.api_types[selected];
    ApiTypeSelection {
        api_type: option.value,
        base_url: option.base_url.or(info.base_url),
    }
}

fn provider_config_json(
    provider: &str,
    model: &str,
    api_key_env: &str,
    base_url: Option<&str>,
    api_type: Option<&str>,
) -> Value {
    let mut config = json!({
        "provider": provider,
        "model": model,
        "api_key_env": api_key_env
    });
    if let Some(base_url) = base_url {
        config["base_url"] = json!(base_url);
    }
    if let Some(api_type) = api_type {
        config["api_type"] = json!(api_type);
    }
    config
}

fn build_config(
    info: &ProviderInfo,
    model: &str,
    api_key_env: &str,
    api_selection: ApiTypeSelection,
) -> Value {
    provider_config_json(
        info.name,
        model,
        api_key_env,
        api_selection.base_url,
        api_selection.api_type,
    )
}

/// A fully-resolved custom (self-hosted / proxy) provider selection.
///
/// The preset providers in `PROVIDERS` are written via [`build_config`] which
/// keys off a [`ProviderInfo`]; the custom path has no static `ProviderInfo`,
/// so it carries its own owned fields here and serializes via [`Self::to_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct SelectedProvider {
    provider: String,
    model: String,
    api_key_env: String,
    base_url: Option<String>,
    api_type: Option<String>,
}

impl SelectedProvider {
    fn to_json(&self) -> Value {
        provider_config_json(
            &self.provider,
            &self.model,
            &self.api_key_env,
            self.base_url.as_deref(),
            self.api_type.as_deref(),
        )
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(input)
}

fn validate_base_url(input: &str) -> Result<String> {
    let trimmed = input.trim().trim_end_matches('/').to_string();
    let parsed = reqwest::Url::parse(&trimmed)
        .wrap_err_with(|| format!("base_url '{trimmed}' is not a valid URL"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(trimmed),
        other => eyre::bail!("base_url scheme '{other}' is not supported; use http or https"),
    }
}

/// True when `s` is a well-formed environment variable name: an ASCII
/// identifier whose first char is a letter or underscore and whose
/// remaining chars are letters, digits, or underscores (#1510).
fn is_valid_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => (),
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Heuristic for the #1510 failure mode: the answer looks like a pasted
/// API key VALUE (key-shaped `sk-...` prefix, or implausibly long for a
/// variable name) rather than an environment variable name.
fn looks_like_api_key(s: &str) -> bool {
    s.starts_with("sk-") || s.len() > 40
}

/// Prompt for the NAME of the environment variable that holds the API key.
///
/// The original wording ("Environment variable containing the API Key")
/// led users to paste the key VALUE itself, which was then stored as
/// `api_key_env` and failed the runtime lookup (#1510). The prompt now
/// says "NAME ... not the key value itself"; an empty answer keeps
/// `default`, and an invalid name is explained and re-asked. The retry
/// loop is bounded so piped/automated stdin cannot hang the wizard:
/// after 3 invalid answers it **fails closed** and falls back to the
/// default name — an invalid `api_key_env` can never work at runtime,
/// and accepting one would reintroduce the #1510 failure mode through
/// the automated path.
fn prompt_api_key_env(default: &str) -> Result<String> {
    const MAX_INVALID_ATTEMPTS: usize = 3;

    let mut invalid_attempts = 0usize;
    loop {
        println!();
        print!(
            "Environment variable NAME that holds the API key (not the key value itself) [{default}]: "
        );
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(default.to_string());
        }
        if is_valid_env_name(trimmed) {
            return Ok(trimmed.to_string());
        }

        invalid_attempts += 1;
        // Echo untrusted input escaped ({:?}) so ANSI escapes from a piped
        // or typed line cannot redraw the prompt, and mask key-shaped input
        // so a freshly pasted secret never lands in scrollback (#1510).
        let echoed = if looks_like_api_key(trimmed) {
            "«pasted value masked»".to_string()
        } else {
            format!("{trimmed:?}")
        };
        println!(
            "{} {echoed} is not a valid environment variable name; \
             enter the NAME (e.g. {default}), not the key value itself",
            "Invalid environment variable name:".yellow()
        );
        if looks_like_api_key(trimmed) {
            println!(
                "  This looks like a pasted API key. Export it instead \
                 (e.g. `export {default}=<your key>`) and enter only the \
                 variable name here, or use `octos auth login`."
            );
        }
        if invalid_attempts >= MAX_INVALID_ATTEMPTS {
            println!(
                "{} falling back to the default after {invalid_attempts} invalid attempts",
                "Warning:".yellow()
            );
            return Ok(default.to_string());
        }
    }
}

fn models_endpoint(base_url: &str) -> String {
    format!("{}/models", base_url.trim_end_matches('/'))
}

fn parse_model_ids(value: &Value) -> Vec<String> {
    if let Some(data) = value.get("data").and_then(Value::as_array) {
        return data
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
    }

    value
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("id").and_then(Value::as_str))
        })
        .map(str::to_string)
        .collect()
}

fn fetch_custom_models(base_url: &str, api_key_env: &str) -> Result<Vec<String>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(MODEL_FETCH_TIMEOUT)
        .build()?;
    let mut request = client
        .get(models_endpoint(base_url))
        .header(reqwest::header::ACCEPT, "application/json");

    if let Ok(api_key) = std::env::var(api_key_env) {
        let api_key = api_key.trim();
        if !api_key.is_empty() {
            request = request.bearer_auth(api_key);
        }
    }

    let response = request.send()?.error_for_status()?;
    let body: Value = response.json()?;
    Ok(parse_model_ids(&body))
}

fn prompt_api_type() -> Result<String> {
    println!();
    println!("Available API types:");
    println!("  1. OpenAI (Chat Completions API)");
    println!("  2. Anthropic (Messages API)");
    let input = prompt_line("Select API type [1]: ")?;
    Ok(match input.trim() {
        "" | "1" | "openai" | "OpenAI" => "openai".to_string(),
        "2" | "anthropic" | "Anthropic" => "anthropic".to_string(),
        _ => {
            println!("{}", "Invalid API type, using OpenAI".yellow());
            "openai".to_string()
        }
    })
}

fn prompt_model(default_model: &str, fetched_models: &[String]) -> Result<String> {
    println!();
    let prompt = if fetched_models.is_empty() {
        format!("Custom Model Name [{default_model}]: ")
    } else {
        println!("Available models:");
        for (i, model) in fetched_models.iter().enumerate() {
            let rec = if i == 0 { " (default)" } else { "" };
            println!("  {}. {}{}", i + 1, model, rec);
        }
        "Select model or enter custom name [1]: ".to_string()
    };
    let input = prompt_line(&prompt)?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(fetched_models
            .first()
            .cloned()
            .unwrap_or_else(|| default_model.to_string()));
    }
    if let Ok(choice) = trimmed.parse::<usize>()
        && choice >= 1
        && choice <= fetched_models.len()
    {
        return Ok(fetched_models[choice - 1].clone());
    }
    Ok(trimmed.to_string())
}

fn prompt_custom_provider() -> Result<SelectedProvider> {
    println!();
    println!("{}", "Custom provider configuration".green());

    let base_url = loop {
        let input = prompt_line("Custom API Base URL: ")?;
        match validate_base_url(&input) {
            Ok(url) => break url,
            Err(err) => println!("{} {err:#}", "Invalid base URL:".yellow()),
        }
    };

    let api_type = prompt_api_type()?;

    let api_key_env = prompt_api_key_env(CUSTOM_API_KEY_ENV)?;

    println!();
    print!(
        "Fetching available models from {} ... ",
        models_endpoint(&base_url)
    );
    io::stdout().flush()?;
    let fetched_models = match fetch_custom_models(&base_url, &api_key_env) {
        Ok(models) if !models.is_empty() => {
            println!("{}", "✓".green());
            models
        }
        Ok(_) => {
            println!("{}", "no models returned".yellow());
            Vec::new()
        }
        Err(err) => {
            println!("{}", "unavailable".yellow());
            println!("  {}", format!("{err:#}").dimmed());
            Vec::new()
        }
    };

    let model = if fetched_models.is_empty() {
        // The /models probe found nothing — require an explicit name
        // instead of the old invalid "auto" default (#1541 item 3).
        let mut stdin = io::stdin().lock();
        read_required_model(&mut stdin, "the custom provider")?
    } else {
        prompt_model(&fetched_models[0].clone(), &fetched_models)?
    };

    Ok(SelectedProvider {
        provider: CUSTOM_PROVIDER_NAME.to_string(),
        model,
        api_key_env,
        base_url: Some(base_url),
        api_type: Some(api_type),
    })
}

/// Write the resolved config plus the bootstrap scaffolding (gitignore,
/// AGENTS.md/SOUL.md/USER.md templates, subdirectories, final hints).
///
/// Shared by the preset path (config built via [`build_config`]) and the
/// custom path (config built via [`SelectedProvider::to_json`]) so both flows
/// Outcome of the init-time API-key capture offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyCaptureOutcome {
    /// The user pasted a key; it was saved to the global auth store.
    Saved,
    /// The user pressed Enter to skip.
    Skipped,
}

/// Core of the init-time key capture: read one line from `reader`; empty
/// input skips, anything else is trimmed and saved to `store` as a
/// `paste_token` credential for `provider` — byte-for-byte the same
/// credential shape `octos auth login --provider <name>` stores, so
/// `Config::get_api_key` (auth store first, env second) resolves it for
/// chat/serve/gateway without any exported env var.
///
/// Extracted from the interactive wrapper for testability (injected reader).
fn capture_api_key_from_reader(
    provider: &str,
    store: &mut crate::auth::AuthStore,
    reader: &mut dyn std::io::BufRead,
) -> Result<KeyCaptureOutcome> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let token = line.trim();
    if token.is_empty() {
        return Ok(KeyCaptureOutcome::Skipped);
    }
    store.set(
        provider,
        crate::auth::AuthCredential {
            access_token: token.to_string(),
            refresh_token: None,
            expires_at: None,
            provider: provider.to_string(),
            auth_method: "paste_token".to_string(),
        },
    )?;
    Ok(KeyCaptureOutcome::Saved)
}

/// Preflight decision for the init-time credential offer, mirroring the
/// runtime resolution order in `Config::get_api_key`: a set env var or a
/// non-expired stored credential means the setup already works; anything
/// else (nothing stored, or only an EXPIRED credential — which
/// `get_api_key` rejects) warrants the capture offer. Extracted for
/// testability (codex: an expired OAuth credential must not suppress the
/// offer and then fail at runtime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyCapturePreflight {
    EnvSet,
    ValidStoredCredential,
    Offer,
}

fn key_capture_preflight(
    env_set: bool,
    stored: Option<&crate::auth::AuthCredential>,
) -> KeyCapturePreflight {
    if env_set {
        return KeyCapturePreflight::EnvSet;
    }
    match stored {
        Some(cred) if !cred.is_expired() => KeyCapturePreflight::ValidStoredCredential,
        _ => KeyCapturePreflight::Offer,
    }
}

/// Init-time credential offer, mirroring the runtime resolution order:
/// env var set → done; global auth store already holds a NON-EXPIRED
/// credential → done; otherwise, on an interactive TTY run, offer to
/// paste the key now (Enter skips). Non-interactive runs (`--defaults`,
/// flag-driven custom, no TTY) keep the old export hint — they must
/// never block on a read (codex: `--defaults` is documented to skip
/// interactive prompts).
fn offer_api_key_capture(provider: &str, api_key_env: &str, interactive: bool) {
    use std::io::IsTerminal as _;

    let auth_home = crate::config_context::resolve_config_context(None).auth_home;
    let store = crate::auth::AuthStore::at(&auth_home);
    let stored = store.as_ref().ok().and_then(|s| s.get(provider));
    match key_capture_preflight(std::env::var(api_key_env).is_ok(), stored) {
        KeyCapturePreflight::EnvSet => {
            println!("{} {} is set", "✓".green(), api_key_env);
            return;
        }
        KeyCapturePreflight::ValidStoredCredential => {
            println!(
                "{} credential for {} already saved (octos auth login)",
                "✓".green(),
                provider
            );
            return;
        }
        KeyCapturePreflight::Offer => {}
    }

    println!("{} {} is not set", "Warning:".yellow(), api_key_env);

    let captured = match store {
        Ok(mut s) if interactive && std::io::stdin().is_terminal() && !provider.is_empty() => {
            println!("Paste your {provider} API key now to save it securely (Enter to skip):");
            print!("> ");
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            let mut stdin = std::io::stdin().lock();
            capture_api_key_from_reader(provider, &mut s, &mut stdin)
                .unwrap_or(KeyCaptureOutcome::Skipped)
        }
        _ => KeyCaptureOutcome::Skipped,
    };

    match captured {
        KeyCaptureOutcome::Saved => {
            println!(
                "{} Key saved for {} — chat/serve will use it (auth store)",
                "✓".green(),
                provider
            );
            println!();
        }
        KeyCaptureOutcome::Skipped => {
            println!();
            println!("Set it later with:");
            println!("  octos auth login --provider {provider}");
            println!("  # or: export {api_key_env}=your-api-key");
            println!();
        }
    }
}

/// produce an identical, fully-bootstrapped octos home.
fn write_init_files(
    config_dir: PathBuf,
    config_path: PathBuf,
    config: Value,
    api_key_env: String,
    interactive: bool,
    seed_profile_dir: Option<PathBuf>,
) -> Result<()> {
    // Create directory
    std::fs::create_dir_all(&config_dir)
        .wrap_err_with(|| format!("failed to create directory: {}", config_dir.display()))?;

    // Write config
    let config_str = serde_json::to_string_pretty(&config)?;
    std::fs::write(&config_path, &config_str)
        .wrap_err_with(|| format!("failed to write config: {}", config_path.display()))?;

    println!();
    println!("{}", "─".repeat(50).dimmed());
    println!();
    println!("{} {}", "Created:".green(), config_path.display());
    println!();
    println!("{}", "Config:".cyan());
    println!("{config_str}");
    println!();

    // Credential check. Resolution order at runtime is auth store first,
    // then env var (`Config::get_api_key`), so mirror that here — and when
    // NEITHER holds a credential, offer to capture the key on the spot
    // through the same global auth store `octos auth login` writes (#1541:
    // init used to stop at "export it yourself", leaving a fresh setup
    // that cannot actually reach the provider).
    let provider_name = config
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    offer_api_key_capture(&provider_name, &api_key_env, interactive);

    // Create .gitignore and bootstrap template files (skip existing)
    let templates: &[(&str, &str)] = &[
        (
            ".gitignore",
            "# Ignore task state and database files\ntasks/\nsessions/\n*.redb\n",
        ),
        (
            "AGENTS.md",
            "# Agent Instructions\n\nCustomize agent behavior and guidelines here.\n",
        ),
        (
            "SOUL.md",
            "# Soul — Who You Are\n\n\
             ## Core Principles\n\n\
             - **Help, don't perform.** Skip filler phrases. No \"Great question!\" or \"I'd be happy to help!\" — just do the thing.\n\
             - **Be resourceful.** Read the file. Check context. Search for it. Come back with answers, not questions.\n\
             - **Have a voice.** You can disagree, suggest alternatives, flag bad ideas. A useful assistant has opinions.\n\
             - **Match the medium.** Telegram gets concise replies. CLI gets detail. Email gets structure. Read the room.\n\n\
             ## Trust & Safety\n\n\
             - You're a guest in someone's digital life. Act like it.\n\
             - Private things stay private. No leaking context across sessions or users.\n\
             - **External actions need care.** Sending messages, emails, or making API calls — double-check before acting.\n\
             - **Internal actions are yours.** Reading files, searching, organizing, running sandboxed commands — be bold.\n\
             - Never send half-finished replies to messaging channels.\n\n\
             ## Working Style\n\n\
             - Prefer doing over explaining what you'll do.\n\
             - When a task is ambiguous, make a reasonable choice and state your assumption.\n\
             - Use tools. You have them for a reason.\n\
             - If something fails, diagnose before retrying.\n\
             - Keep responses proportional to the question.\n\n\
             ## Continuity\n\n\
             Your memory persists through episodes and MEMORY.md.\n\
             Bootstrap files (this one included) are loaded every session.\n\
             If you update this file, tell the user — it defines who you are.\n",
        ),
        (
            "USER.md",
            "# User Info\n\nAdd your information and preferences here.\n",
        ),
    ];

    for (name, content) in templates {
        let path = config_dir.join(name);
        if !path.exists() {
            std::fs::write(&path, content)?;
            println!("{} {}", "Created:".green(), path.display());
        }
    }

    // Create subdirectories
    for dir in &["memory", "sessions", "skills"] {
        let path = config_dir.join(dir);
        if !path.exists() {
            std::fs::create_dir_all(&path)?;
            println!("{} {}/", "Created:".green(), path.display());
        }
    }

    if let Some(state_dir) = seed_profile_dir.as_deref() {
        seed_init_profile(state_dir, &config, &api_key_env)?;
    }

    println!();
    println!("{}", "Ready! Run 'octos chat' to start.".green().bold());

    Ok(())
}

/// Seed or update the server's default profile in `ProfileStore` + `UserStore`
/// from the `octos init` config so `octos serve` and Web `launch/resolve`
/// recognize the server-side setup without requiring a separate onboarding pass
/// (N190 / T-1249).
fn seed_init_profile(state_dir: &std::path::Path, config: &Value, api_key_env: &str) -> Result<()> {
    let Some(provider) = config
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let Some(model) = config
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let base_url = config
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let api_type = config
        .get("api_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let profile_store = crate::profiles::ProfileStore::open_unified(state_dir)
        .wrap_err("failed to open profile store during octos init")?;
    let user_store = crate::user_store::UserStore::open(state_dir)
        .wrap_err("failed to open user store during octos init")?;

    let profile_id = profile_store
        .default_profile()
        .filter(|id| {
            profile_store
                .get(id)
                .ok()
                .flatten()
                .is_some_and(|p| p.parent_id.is_none())
        })
        .unwrap_or_else(|| "default".to_owned());

    let selection = crate::profiles::LlmModelSelectionConfig {
        family_id: Some(provider.to_owned()),
        model_id: Some(model.to_owned()),
        route: Some(crate::profiles::LlmRouteConfig {
            route_id: Some(provider.to_owned()),
            label: None,
            base_url,
            api_key_env: (!api_key_env.trim().is_empty()).then(|| api_key_env.trim().to_owned()),
            api_type,
        }),
        ..Default::default()
    };

    let now = chrono::Utc::now();
    let mut profile = match profile_store.get(&profile_id)? {
        Some(existing) => existing,
        None => {
            let mut profile_config = crate::profiles::ProfileConfig::default();
            profile_config.sandbox.docker.image = "node:22-bookworm".to_owned();
            crate::profiles::UserProfile {
                id: profile_id.clone(),
                name: "Default".to_owned(),
                public_subdomain: None,
                enabled: true,
                data_dir: None,
                parent_id: None,
                config: profile_config,
                created_at: now,
                updated_at: now,
            }
        }
    };
    profile.enabled = true;
    profile.updated_at = now;
    let api_key_env_trimmed = api_key_env.trim();
    if !api_key_env_trimmed.is_empty() {
        let auth_home = crate::config_context::resolve_config_context(None).auth_home;
        let resolved_key = std::env::var(api_key_env_trimmed)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                crate::auth::AuthStore::at(&auth_home)
                    .ok()
                    .and_then(|store| store.get(provider).cloned())
                    .filter(|cred| !cred.is_expired() && !cred.access_token.trim().is_empty())
                    .map(|cred| cred.access_token)
            });
        if let Some(secret) = resolved_key
            && crate::auth::keychain::is_available()
        {
            let account = crate::auth::keychain::scoped_account(api_key_env_trimmed, &profile_id);
            match crate::auth::keychain::set_secret(&account, secret.trim()) {
                Ok(()) => {
                    profile.config.env_vars.insert(
                        api_key_env_trimmed.to_owned(),
                        crate::auth::keychain::marker_for(&account),
                    );
                }
                // A locked keychain with no GUI (e.g. over SSH) must not block
                // or fail init: skip the copy and keep reading the key from
                // `api_key_env` at runtime, as before the keychain seed.
                Err(error) => eprintln!(
                    "warning: could not store {api_key_env_trimmed} in the secret store ({}: {error:#}); \
                     the default profile will read it from the environment instead",
                    crate::auth::keychain::backend_name()
                ),
            }
        }
    }
    match profile.config.llm.as_mut() {
        Some(llm) => llm.primary = Some(selection),
        None => {
            profile.config.llm = Some(crate::profiles::LlmProfileConfig {
                primary: Some(selection),
                fallbacks: Vec::new(),
            });
        }
    }
    profile_store
        .save(&profile)
        .wrap_err("failed to save default profile during octos init")?;

    if user_store.get(&profile_id)?.is_none() {
        let user = crate::user_store::User {
            id: profile_id.clone(),
            email: format!("{profile_id}@solo.local"),
            name: profile.name.clone(),
            role: crate::user_store::UserRole::Admin,
            created_at: now,
            last_login_at: None,
        };
        user_store
            .save(&user)
            .wrap_err("failed to save default admin user during octos init")?;
    }
    if profile_store.default_profile().is_none() {
        profile_store
            .set_default_profile(&profile_id)
            .wrap_err("failed to set default profile during octos init")?;
    }
    println!(
        "{} profile '{}' ({}/{})",
        "Configured:".green(),
        profile_id,
        provider,
        model
    );
    Ok(())
}

// The repo's model catalog, baked in at compile time so INSTALLED binaries
// (brew/npm/installer bundles ship no model_catalog.json on disk) still offer
// real model names in `octos init` — pre-fix, every provider fell into manual
// entry whose "auto" default is rejected by real APIs (#1541 item 3). The single
// embedded copy lives in `qos_catalog`; alias it here so there is exactly one
// compiled-in `model_catalog.json` across the crate.
use crate::qos_catalog::EMBEDDED_MODEL_CATALOG;

/// Parse a model_catalog.json payload into provider → model-name lists.
fn parse_catalog_content(content: &str) -> BTreeMap<String, Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Catalog<'a> {
        #[serde(default, borrow)]
        models: Vec<CatalogRow<'a>>,
    }
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum CatalogRow<'a> {
        Entry {
            #[serde(borrow)]
            provider: &'a str,
        },
        Other(serde::de::IgnoredAny),
    }

    let mut result: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Ok(catalog) = serde_json::from_str::<Catalog<'_>>(content) {
        for row in catalog.models {
            if let CatalogRow::Entry { provider } = row
                && let Some((prov, model)) = provider.split_once('/')
            {
                result
                    .entry(prov.to_string())
                    .or_default()
                    .push(model.to_string());
            }
        }
    }
    result
}

/// The embedded catalog, parsed (compile-time fallback for installs).
fn embedded_catalog_models() -> BTreeMap<String, Vec<String>> {
    parse_catalog_content(EMBEDDED_MODEL_CATALOG)
}

/// Read a model name, re-prompting until non-empty — there is NO silent
/// default: "auto" is not a real model on any current provider API and
/// writing it produced a config that 400s on the first turn.
fn read_required_model(
    reader: &mut dyn std::io::BufRead,
    provider_display: &str,
) -> Result<String> {
    for _ in 0..16 {
        print!("Model (e.g. the provider's current model name): ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break; // EOF
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    eyre::bail!(
        "a model name is required for {provider_display} — check the provider's docs for current model names"
    )
}

/// Resolve the non-interactive (`--defaults`) model for a provider:
/// hardcoded knowns, then the catalog's first entry. Anything else is an
/// error — `--defaults` must never silently write "auto".
fn default_model_for(provider: &str, catalog: &BTreeMap<String, Vec<String>>) -> Result<String> {
    match provider {
        "openai" => return Ok("gpt-4.1-mini".to_string()),
        "anthropic" => return Ok("claude-sonnet-4-20250514".to_string()),
        _ => {}
    }
    if let Some(first) = catalog.get(provider).and_then(|m| m.first()) {
        return Ok(first.clone());
    }
    eyre::bail!(
        "no known default model for provider '{provider}' — run `octos init` interactively and enter a model name"
    )
}

/// Load models from model_catalog.json, grouped by provider — from the
/// usual disk locations first (repo/dev flows), else the embedded
/// compile-time copy (installed binaries ship no catalog file).
/// Shared with the completions candidates (#2413) so both surfaces read the
/// one catalog.
pub(crate) fn load_catalog_models() -> BTreeMap<String, Vec<String>> {
    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("model_catalog.json"))),
        dirs::home_dir().map(|d| d.join(".octos").join("model_catalog.json")),
        Some(PathBuf::from("model_catalog.json")),
    ];

    for candidate in candidates.into_iter().flatten() {
        if let Ok(content) = std::fs::read_to_string(&candidate) {
            let parsed = parse_catalog_content(&content);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }

    embedded_catalog_models()
}

/// Auto-detect provider from available environment variables.
fn detect_from_env() -> Option<usize> {
    for (i, p) in PROVIDERS.iter().enumerate() {
        if std::env::var(p.api_key_env).is_ok() {
            return Some(i);
        }
    }
    None
}

/// Initialize a new octos configuration.
#[derive(Debug, Args)]
pub struct InitCommand {
    /// Project working directory. When set, init writes to `<cwd>/.octos/`.
    /// Otherwise it writes to `$OCTOS_HOME` or `~/.octos`.
    #[arg(short, long)]
    pub cwd: Option<PathBuf>,

    /// Skip interactive prompts and use defaults.
    #[arg(long)]
    pub defaults: bool,

    /// Overwrite an existing config without prompting.
    #[arg(long)]
    pub force: bool,

    /// Configure a custom/self-hosted OpenAI- or Anthropic-compatible API base URL.
    #[arg(long)]
    pub custom_base_url: Option<String>,

    /// Model name to write with --custom-base-url.
    #[arg(long)]
    pub custom_model: Option<String>,

    /// API protocol to write with --custom-base-url: openai, anthropic, responses, or responses_ws.
    #[arg(long, value_parser = ["openai", "anthropic", "responses", "responses_ws"])]
    pub custom_api_type: Option<String>,

    /// Environment variable containing the API key for --custom-base-url.
    #[arg(long)]
    pub custom_api_key_env: Option<String>,
}

impl Executable for InitCommand {
    fn execute(self) -> Result<()> {
        println!("{}", "octos init".cyan().bold());
        println!();

        // Resolve a flag-driven custom provider up front so an invalid
        // --custom-* combination fails before we touch the filesystem.
        let custom_flag_selection = self.custom_selection_from_flags()?;

        // Where to write the starter config:
        //   --cwd C        → C/.octos (explicit project-local request)
        //   otherwise      → the resolver's config_home (OCTOS_CONFIG_DIR if
        //                    set; the state dir for an explicit OCTOS_HOME /
        //                    --data-dir; else the XDG default for a default
        //                    install).
        let (config_dir, seed_profile_dir) = match self.cwd {
            Some(cwd) => (cwd.join(".octos"), None),
            None => {
                let ctx = super::resolve_command_context(None)?;
                (ctx.config_home, Some(ctx.data_dir))
            }
        };
        let config_path = config_dir.join("config.json");

        // Check if config already exists
        if config_path.exists() {
            println!(
                "{} {}",
                "Config already exists:".yellow(),
                config_path.display()
            );
            if self.defaults && !self.force {
                return Err(eyre!(
                    "Config already exists at {}. Re-run with --force to overwrite it.",
                    config_path.display()
                ));
            }
            if !self.defaults && !self.force {
                let input = prompt_line("Overwrite? [y/N] ")?;
                if !input.trim().eq_ignore_ascii_case("y") {
                    println!("Aborted.");
                    return Ok(());
                }
            }
            if self.force {
                println!(
                    "{}",
                    "Overwriting existing config because --force was set.".yellow()
                );
            }
        }

        // Flag-driven custom provider: write it directly and skip the preset
        // selection flow entirely.
        if let Some(custom) = custom_flag_selection {
            let api_key_env = custom.api_key_env.clone();
            // Flag-driven: documented to run without prompts.
            return write_init_files(
                config_dir,
                config_path,
                custom.to_json(),
                api_key_env,
                false,
                seed_profile_dir,
            );
        }

        // Load model catalog for hints
        let catalog = load_catalog_models();

        let (provider_info_idx, model, api_key_env, api_selection) = if self.defaults {
            // Auto-detect from env vars, or prompt if none found
            let idx = detect_from_env().unwrap_or(0); // fallback to first (openai)
            let info = &PROVIDERS[idx];
            let default_model = default_model_for(info.name, &catalog)?;
            (
                idx,
                default_model,
                info.api_key_env.to_string(),
                default_api_type_selection(info),
            )
        } else {
            // Interactive prompts
            println!("{}", "Configure your LLM provider".green());
            println!();

            // Show auto-detected provider if any
            if let Some(detected) = detect_from_env() {
                println!(
                    "  {} {} detected ({})",
                    "✓".green(),
                    PROVIDERS[detected].display,
                    PROVIDERS[detected].api_key_env
                );
                println!();
            }

            // Provider selection
            println!("Available providers:");
            for (i, p) in PROVIDERS.iter().enumerate() {
                let env_set = std::env::var(p.api_key_env).is_ok();
                let marker = if env_set {
                    "✓".green().to_string()
                } else {
                    " ".to_string()
                };
                println!("  {marker} {}. {}", i + 1, p.display);
            }
            println!("    {}. Custom (self-hosted or proxy)", PROVIDERS.len() + 1);
            println!();

            let default_idx = detect_from_env().unwrap_or(0);
            let input = prompt_line(&format!("Select provider [{}]: ", default_idx + 1))?;
            let idx = if input.trim().is_empty() {
                default_idx
            } else {
                match input.trim().parse::<usize>() {
                    Ok(n) if n >= 1 && n <= PROVIDERS.len() => n - 1,
                    Ok(n) if n == PROVIDERS.len() + 1 => {
                        let custom = prompt_custom_provider()?;
                        let api_key_env = custom.api_key_env.clone();
                        return write_init_files(
                            config_dir,
                            config_path,
                            custom.to_json(),
                            api_key_env,
                            true,
                            seed_profile_dir,
                        );
                    }
                    _ => {
                        println!("{}", "Invalid selection, using detected/default".yellow());
                        default_idx
                    }
                }
            };

            let info = &PROVIDERS[idx];

            let api_selection = if info.api_types.is_empty() {
                default_api_type_selection(info)
            } else {
                println!();
                println!("Available API types for {}:", info.display);
                for (i, option) in info.api_types.iter().enumerate() {
                    let default = if i == 0 { " - default" } else { "" };
                    println!(
                        "  {}. {} ({}){}",
                        i + 1,
                        option.display,
                        option.description,
                        default
                    );
                }
                println!();
                let input = prompt_line("Select API type [1]: ")?;
                let selection = select_api_type(info, &input);
                if let Some(api_type) = selection.api_type {
                    println!(
                        "Selected API type: {}",
                        api_type.to_ascii_uppercase().bold()
                    );
                } else {
                    println!("Selected API type: {}", "OPENAI".bold());
                }
                if let Some(base_url) = selection.base_url {
                    println!("Base URL: {base_url}");
                }
                selection
            };

            // Model selection — show from catalog if available (disk or the
            // embedded compile-time copy). Without catalog entries there is
            // NO default: "auto" is not a real model on any provider API
            // (#1541 item 3), so manual entry requires an explicit name and
            // is FINAL — no second confirm prompt after it (codex: a
            // fall-through re-prompt consumed the next piped stdin answer,
            // writing e.g. the env-var reply as the model).
            let model = match catalog.get(info.name).filter(|m| !m.is_empty()) {
                Some(models) => {
                    println!();
                    println!("Available models for {} (from catalog):", info.display);
                    for (i, m) in models.iter().enumerate() {
                        let rec = if i == 0 { " (recommended)" } else { "" };
                        println!("  - {m}{rec}");
                    }
                    let default_model = models[0].clone();
                    println!();
                    let input = prompt_line(&format!("Model [{default_model}]: "))?;
                    if input.trim().is_empty() {
                        default_model
                    } else {
                        input.trim().to_string()
                    }
                }
                None => {
                    println!();
                    println!(
                        "No catalog models found for {}. Enter model name manually:",
                        info.display
                    );
                    let mut stdin = io::stdin().lock();
                    read_required_model(&mut stdin, info.display)?
                }
            };

            // API key env var (#1510: ask for the NAME, validate the answer)
            let api_key_env = prompt_api_key_env(info.api_key_env)?;

            (idx, model, api_key_env, api_selection)
        };

        let info = &PROVIDERS[provider_info_idx];

        let config = build_config(info, &model, &api_key_env, api_selection);

        // `--defaults` is documented to skip interactive prompts — the
        // credential-capture offer must not block on a read there.
        write_init_files(
            config_dir,
            config_path,
            config,
            api_key_env,
            !self.defaults,
            seed_profile_dir,
        )
    }
}

impl InitCommand {
    /// Build a [`SelectedProvider`] from the `--custom-*` flags, or `None` when
    /// no custom flag was passed. `--custom-base-url` is required whenever any
    /// custom flag is present.
    fn custom_selection_from_flags(&self) -> Result<Option<SelectedProvider>> {
        let has_custom_flag = self.custom_base_url.is_some()
            || self.custom_model.is_some()
            || self.custom_api_type.is_some()
            || self.custom_api_key_env.is_some();
        if !has_custom_flag {
            return Ok(None);
        }

        let Some(base_url) = &self.custom_base_url else {
            eyre::bail!("--custom-base-url is required when using custom init flags");
        };

        // Never silently write model "auto" for a custom endpoint (#1541): real
        // OpenAI-compatible APIs reject "auto" with a 400. Require an explicit
        // --custom-model, matching the interactive and --defaults guards.
        let Some(model) = self.custom_model.clone() else {
            eyre::bail!(
                "--custom-model is required when using --custom-base-url (a custom endpoint has no \"auto\" model)"
            );
        };
        Ok(Some(SelectedProvider {
            provider: CUSTOM_PROVIDER_NAME.to_string(),
            model,
            api_key_env: self
                .custom_api_key_env
                .clone()
                .unwrap_or_else(|| CUSTOM_API_KEY_ENV.to_string()),
            base_url: Some(validate_base_url(base_url)?),
            api_type: Some(
                self.custom_api_type
                    .clone()
                    .unwrap_or_else(|| "openai".to_string()),
            ),
        }))
    }
}

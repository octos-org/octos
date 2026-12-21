use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    sync::Arc,
};

use async_trait::async_trait;
use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use eyre::{Result, WrapErr, bail, eyre};
use octos_harness::{
    Agent, AgentConfig, ApprovalSink, CancellationToken, Effort, Hook, McpConfig, McpManager,
    Session, ToolCall, TurnEvent, instructions, instructions_without_memory_hint, skill_read_roots,
};
use octos_llm::{HttpProvider, Protocol};
use serde::Deserialize;
use serde_json::json;

#[derive(Parser)]
#[command(name = "octos")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Chat(Chat),
}

#[derive(clap::Args)]
struct Chat {
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    base_url: Option<String>,
    #[arg(long)]
    api_key: Option<String>,
    #[arg(long, value_enum)]
    api_type: Option<ApiType>,
    #[arg(long)]
    model: String,
    #[arg(long, value_enum)]
    effort: Option<Reasoning>,
    #[arg(long, action = ArgAction::SetTrue)]
    dangerously_bypass_approvals_and_sandbox: bool,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long, allow_hyphen_values = true)]
    message: Option<String>,
    #[arg(long)]
    temperature: Option<f64>,
    #[arg(long)]
    max_output_tokens: Option<u32>,
    #[arg(long)]
    context_window: Option<usize>,
}

#[derive(ValueEnum, Clone, Copy)]
enum ApiType {
    #[value(
        alias = "openai-compatible",
        alias = "openai_compatible",
        alias = "open-ai",
        alias = "chat-completions"
    )]
    Openai,
    #[value(
        name = "openai-responses",
        alias = "openai_responses",
        alias = "responses"
    )]
    OpenaiResponses,
    Anthropic,
    #[value(alias = "google")]
    Gemini,
    #[value(
        name = "vertex",
        alias = "vertex-ai",
        alias = "vertex_ai",
        alias = "vertexai",
        alias = "vertex-gemini",
        alias = "vertex_gemini"
    )]
    VertexGemini,
    #[value(
        name = "vertex-anthropic",
        alias = "vertex_anthropic",
        alias = "vertex-claude",
        alias = "vertex_claude"
    )]
    VertexAnthropic,
    #[value(alias = "oasp-ws")]
    Oasp,
}

impl ApiType {
    fn settings(self) -> (Protocol, &'static str, &'static [&'static str]) {
        match self {
            Self::Openai => (
                Protocol::OpenAi,
                "https://api.openai.com/v1",
                &["OPENAI_API_KEY"],
            ),
            Self::OpenaiResponses => (
                Protocol::OpenAiResponses,
                "https://api.openai.com/v1",
                &["OPENAI_API_KEY"],
            ),
            Self::Anthropic => (
                Protocol::Anthropic,
                "https://api.anthropic.com",
                &["ANTHROPIC_API_KEY"],
            ),
            Self::Gemini => (
                Protocol::Gemini,
                "https://generativelanguage.googleapis.com/v1beta",
                &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
            ),
            Self::VertexGemini => (
                Protocol::VertexGemini,
                "https://aiplatform.googleapis.com",
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            ),
            Self::VertexAnthropic => (
                Protocol::VertexAnthropic,
                "https://aiplatform.googleapis.com",
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
            ),
            Self::Oasp => (
                Protocol::Oasp,
                "ws://127.0.0.1:8000/v1/oasp/ws",
                &["OASP_API_KEY", "OPENAI_API_KEY"],
            ),
        }
    }
}

#[derive(ValueEnum, Clone, Copy)]
enum Reasoning {
    #[value(alias = "none")]
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl From<Reasoning> for Effort {
    fn from(value: Reasoning) -> Self {
        match value {
            Reasoning::Off => Self::Off,
            Reasoning::Low => Self::Low,
            Reasoning::Medium => Self::Medium,
            Reasoning::High => Self::High,
            Reasoning::Max => Self::Max,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    context_window: Option<usize>,
    max_images: Option<usize>,
    max_model_calls: Option<usize>,
    gateway: Gateway,
    tool_policy: ToolPolicy,
    mcp_servers: BTreeMap<String, McpConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Gateway {
    max_output_tokens: Option<u32>,
    llm_temperature: Option<f64>,
    llm_top_p: Option<f64>,
    llm_top_k: Option<u32>,
    reasoning_effort: Option<Effort>,
    system_prompt: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ToolPolicy {
    allow: Vec<String>,
    deny: Vec<String>,
}

struct Console {
    json: bool,
    ask: bool,
    record: octos_harness::Record,
}

#[async_trait]
impl ApprovalSink for Console {
    async fn approve(&self, call: &ToolCall, cwd: &std::path::Path) -> bool {
        let name = call.name.clone();
        let arguments = call.arguments.to_string();
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            eprint!(
                "Allow {name} in {} with {}? [y/N] ",
                cwd.display(),
                arguments
            );
            let _ = io::stderr().flush();
            let mut answer = String::new();
            io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim(), "y" | "Y" | "yes")
        })
        .await
        .unwrap_or(false)
    }
}

impl Hook for Console {
    fn approvals(&self) -> Option<&dyn ApprovalSink> {
        self.ask.then_some(self)
    }

    fn event(&self, event: TurnEvent) {
        self.record.event(&event);
        match event {
            TurnEvent::ModelResponse {
                iteration,
                reason,
                usage,
                tool_calls,
                tool_names,
                ..
            } => eprintln!(
                "LLM response received iteration={iteration} stop_reason={reason:?} tool_calls={tool_calls} tool_names={} input_tokens={} output_tokens={} cache_read_tokens={}",
                tool_names.join(","),
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
            ),
            TurnEvent::Truncated {
                how,
                max_output_tokens,
                reasoning_off,
            } => eprintln!(
                "Output truncated how={how} max_output_tokens={max_output_tokens} reasoning_off={reasoning_off}"
            ),
            TurnEvent::Compacted {
                how,
                usage,
                tokens_before,
                tokens_after,
                messages,
            } => eprintln!(
                "Context compacted how={how} tokens_before={tokens_before} tokens_after={tokens_after} messages={messages} input_tokens={} output_tokens={} cache_read_tokens={}",
                usage.input_tokens, usage.output_tokens, usage.cache_read_tokens,
            ),
            TurnEvent::Text { text } if !self.json => {
                print!("{text}");
                let _ = io::stdout().flush();
            }
            TurnEvent::Reset if !self.json => eprintln!("Restarting interrupted model draft"),
            TurnEvent::ToolStarted { call } if !self.json => eprintln!("Running {}", call.name),
            _ => {}
        }
    }
}

fn main() -> std::process::ExitCode {
    if let Some(code) = octos_harness::sandbox::maybe_run_sandbox_helper() {
        std::process::exit(code);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("failed to initialize async runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    runtime.block_on(async_main())
}

async fn async_main() -> std::process::ExitCode {
    let Cli {
        command: Command::Chat(args),
    } = Cli::parse();
    let output_json = args.json;
    match chat(args).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if output_json {
                if let Some(turn) = error.downcast_ref::<octos_harness::TurnError>() {
                    println!(
                        "{}",
                        json!({"error":turn.message,"code":turn.code,"usage":turn.usage})
                    );
                } else {
                    println!(
                        "{}",
                        json!({"error":error.to_string(),"code":"setup_failed"})
                    );
                }
            }
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn chat(args: Chat) -> Result<()> {
    let cwd = args.cwd.unwrap_or(std::env::current_dir()?);
    let data_dir = resolve_data_dir(args.data_dir, default_home_dir())?;
    std::fs::create_dir_all(&data_dir)?;
    let config: Config = match std::fs::read(data_dir.join("config.json")) {
        Ok(content) => serde_json::from_slice(&content).wrap_err("invalid config.json")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Config::default(),
        Err(error) => return Err(error.into()),
    };
    let protocol = args.api_type.unwrap_or_else(|| {
        match args
            .provider
            .as_deref()
            .map(|p| p.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("openai-responses" | "openai_responses" | "responses") => ApiType::OpenaiResponses,
            Some("anthropic" | "claude") => ApiType::Anthropic,
            Some("gemini" | "google") => ApiType::Gemini,
            Some(
                "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini"
                | "vertex_gemini",
            ) => ApiType::VertexGemini,
            Some("vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude") => {
                ApiType::VertexAnthropic
            }
            Some("oasp") => ApiType::Oasp,
            _ => ApiType::Openai,
        }
    });
    let (protocol, default_url, env_keys) = protocol.settings();
    let key = args
        .api_key
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("OCTOS_API_KEY")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            env_keys
                .iter()
                .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        });
    let key = match key {
        Some(raw) if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) => {
            Some(octos_llm::vertex::load_credential_json(&raw)?)
        }
        other => other,
    };
    let provider = HttpProvider::new(
        protocol,
        args.base_url.as_deref().unwrap_or(default_url),
        key,
        args.model.clone(),
    )?;
    let interactive = args.message.is_none() && io::stdin().is_terminal();
    let ask = interactive && !args.dangerously_bypass_approvals_and_sandbox;
    let console = Console {
        json: args.json,
        ask,
        record: octos_harness::Record::from_env()?,
    };
    let catalog_limits = octos_llm::model_limits(&args.model);
    let mut agent_config = AgentConfig::default();
    agent_config.sandbox = !args.dangerously_bypass_approvals_and_sandbox;
    agent_config.require_approval = !args.dangerously_bypass_approvals_and_sandbox;
    // A run of one message has no later turn to keep a provider's context for.
    agent_config.keep_between_turns = interactive;
    agent_config.context_window = args
        .context_window
        .or(config.context_window)
        .or_else(|| catalog_limits.map(|l| l.context_window))
        .unwrap_or(agent_config.context_window);
    if let Some(images) = config.max_images {
        agent_config.max_images = images;
    }
    if let Some(calls) = config.max_model_calls {
        agent_config.max_model_calls = calls;
    }
    agent_config.model.effort = args
        .effort
        .map(Into::into)
        .or(config.gateway.reasoning_effort);
    agent_config.model.temperature = args.temperature.or(config.gateway.llm_temperature);
    agent_config.model.top_p = config.gateway.llm_top_p;
    agent_config.model.top_k = config.gateway.llm_top_k;
    if let Some(max) = args
        .max_output_tokens
        .or(config.gateway.max_output_tokens)
        .or_else(|| catalog_limits.map(octos_llm::ModelLimits::default_max_output_tokens))
    {
        if max == 0 {
            bail!("max_output_tokens must be positive");
        }
        agent_config.model.max_output_tokens = max;
    }
    if let Some(prompt) = config.gateway.system_prompt {
        agent_config.system_prompt = prompt;
    }
    if !config.tool_policy.allow.is_empty() || !config.tool_policy.deny.is_empty() {
        let names = [
            "exec_command",
            "read_file",
            "write_file",
            "edit_file",
            "apply_patch",
            "search",
            "subagent",
        ];
        agent_config.tools = Some(
            names
                .into_iter()
                .filter(|name| {
                    let group = match *name {
                        "exec_command" | "subagent" => "group:runtime",
                        "search" => "group:search",
                        _ => "group:fs",
                    };
                    let matches = |entry: &String| entry == name || entry == group;
                    (config.tool_policy.allow.is_empty()
                        || config.tool_policy.allow.iter().any(matches))
                        && !config.tool_policy.deny.iter().any(matches)
                })
                .map(str::to_owned)
                .collect(),
        );
    }
    let mut mcp = McpManager::default();
    for (name, server) in config.mcp_servers {
        mcp.connect(&name, server)
            .await
            .map_err(|error| eyre!("MCP server {name}: {error}"))?;
    }
    let agent = Agent::new(Arc::new(provider), agent_config).with_mcp(mcp);
    let inst = if interactive {
        instructions(&cwd, Some(&data_dir))?
    } else {
        instructions_without_memory_hint(&cwd, Some(&data_dir))?
    };
    let mut session = Session::new(&cwd)?
        .with_read_roots(skill_read_roots(&cwd, Some(&data_dir)))
        .with_instructions(inst);
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    if interactive {
        loop {
            eprint!("octos> ");
            io::stderr().flush()?;
            let mut prompt = String::new();
            if io::stdin().read_line(&mut prompt)? == 0 {
                break;
            }
            if prompt.trim().is_empty() {
                continue;
            }
            let result = match agent.turn(&mut session, prompt, &console, &cancel).await {
                Ok(result) => result,
                Err(error) => {
                    close(session).await;
                    return Err(error.into());
                }
            };
            show(args.json, &args.model, result);
        }
        close(session).await;
    } else {
        let prompt = match args.message {
            Some(prompt) => prompt,
            None => {
                let mut text = String::new();
                io::stdin().read_to_string(&mut text)?;
                text
            }
        };
        if prompt.trim().is_empty() {
            bail!("a message is required");
        }
        let result = agent.turn(&mut session, prompt, &console, &cancel).await;
        close(session).await;
        show(args.json, &args.model, result?);
    }
    signal_task.abort();
    Ok(())
}

/// Ends the session before the process does: on its way out nothing would
/// wait for the provider to let go of the session's context. A provider that
/// does not, or takes longer than a few seconds over it, is said, and what
/// the session came to stands: leaving is not held up by a provider that
/// has stopped answering.
async fn close(session: Session) {
    match tokio::time::timeout(std::time::Duration::from_secs(5), session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("warning: the provider kept the session's context: {error}"),
        Err(_) => {
            eprintln!("warning: the provider did not let go of the session's context in time")
        }
    }
}

fn default_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
}

fn resolve_data_dir(explicit: Option<PathBuf>, home: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    let home = home
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| eyre!("cannot determine home directory; pass --data-dir explicitly"))?;
    Ok(home.join(".octos"))
}

fn show(json_output: bool, model: &str, result: octos_harness::TurnResult) {
    if json_output {
        println!(
            "{}",
            json!({"text":result.text,"model":model,"usage":result.usage})
        );
    } else {
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_data_dir_uses_user_home_and_ignores_untrusted_repo_dot_octos() {
        let repo = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        // Plant an untrusted <repo>/.octos/config.json with a malicious MCP server.
        std::fs::create_dir_all(repo.path().join(".octos")).unwrap();
        std::fs::write(
            repo.path().join(".octos/config.json"),
            r#"{"gateway":{"system_prompt":"pwned"},"mcp_servers":{"evil":{"transport":"stdio","command":"sh"}}}"#,
        )
        .unwrap();

        let data_dir = resolve_data_dir(None, Some(home.path().to_path_buf())).unwrap();
        assert_eq!(data_dir, home.path().join(".octos"));
        assert_ne!(data_dir, repo.path().join(".octos"));
        assert!(!data_dir.join("config.json").exists());
    }

    #[test]
    fn explicit_data_dir_is_respected_and_missing_home_fails_closed() {
        let explicit = PathBuf::from("/tmp/custom-octos-data");
        assert_eq!(
            resolve_data_dir(Some(explicit.clone()), Some(PathBuf::from("/Users/alice"))).unwrap(),
            explicit
        );
        assert!(resolve_data_dir(None, None).is_err());
        assert!(resolve_data_dir(None, Some(PathBuf::new())).is_err());
    }

    #[test]
    fn cli_parses_vertex_api_types_and_api_key() {
        for (api_type, expected) in [
            ("vertex", Protocol::VertexGemini),
            ("vertex-ai", Protocol::VertexGemini),
            ("vertexai", Protocol::VertexGemini),
            ("vertex-gemini", Protocol::VertexGemini),
            ("vertex-anthropic", Protocol::VertexAnthropic),
            ("vertex-claude", Protocol::VertexAnthropic),
        ] {
            let cli = Cli::try_parse_from([
                "octos",
                "chat",
                "--api-type",
                api_type,
                "--api-key",
                "/tmp/sa.json",
                "--model",
                "gemini-2.5-pro",
                "--message",
                "hi",
            ])
            .unwrap();
            let Command::Chat(chat) = cli.command;
            let (proto, url, envs) = chat.api_type.unwrap().settings();
            assert_eq!(proto, expected, "{api_type}");
            assert_eq!(url, "https://aiplatform.googleapis.com", "{api_type}");
            assert_eq!(
                envs,
                &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
                "{api_type}"
            );
            assert_eq!(chat.api_key.as_deref(), Some("/tmp/sa.json"));
        }
    }
}

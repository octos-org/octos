//! octos with nothing attached.
//!
//! The kernel loop, one model and a shell tool: no profile, no stored
//! sessions or memory, no skills, no MCP, no approval, budgets or retries.
//! `--tools` and `--ext` attach the few optional pieces this crate has.
//! Everything else octos does is added around the same loop by the full
//! binary; this is what is left when none of it is loaded. `octos --minimal`
//! (or `--bare`) hands over to [`run`] before anything else is set up.

mod bash;
mod ext;
mod files;

use std::io::{BufRead, Write};
use std::sync::Arc;

use clap::Parser;
use eyre::{Result, WrapErr, bail};
use octos_kernel::{
    Agent, AnthropicProvider, CancellationToken, Event, Hook, LlmModel, LlmProvider, Message,
    MessageRole, OpenAIProvider, RunEnd, TokenUsage,
};

/// octos with nothing attached: the loop, a model and a shell tool.
#[derive(Parser)]
#[command(name = "octos --minimal", version)]
struct Args {
    /// Model id, as the endpoint names it. Default: $OCTOS_MODEL.
    #[arg(long)]
    model: Option<String>,
    /// Endpoint base URL. Default: $OCTOS_BASE_URL, else the API's own.
    #[arg(long)]
    base_url: Option<String>,
    /// Wire protocol of the endpoint.
    #[arg(long, default_value = "openai", value_parser = ["openai", "anthropic"])]
    api_type: String,
    /// Environment variable holding the API key. Default: OPENAI_API_KEY or
    /// ANTHROPIC_API_KEY, by `--api-type`.
    #[arg(long)]
    api_key_env: Option<String>,
    /// Tools to load, comma separated: bash, read, write, edit. `none` loads no tool.
    #[arg(long, default_value = "bash", value_delimiter = ',')]
    tools: Vec<String>,
    /// Extensions to attach, comma separated. `approve` asks on the terminal
    /// before each tool call; `turns=N` ends a run after N turns; `save=FILE`
    /// appends every message to FILE as JSON lines. None by default.
    #[arg(long, value_delimiter = ',')]
    ext: Vec<String>,
    /// Replaces the built-in system prompt.
    #[arg(long)]
    system: Option<String>,
    /// Context window of the model in tokens; the session is summarised
    /// before a request that would not fit.
    #[arg(long, default_value_t = 128_000)]
    context_window: u32,
    /// Print one JSON object with the answer and token counts instead of
    /// streaming text.
    #[arg(long)]
    json: bool,
    /// One message to answer. Without it, each line of standard input is a message.
    #[arg(short, long)]
    message: Option<String>,
}

/// Prints the run as it happens: answer text to stdout, tool calls to stderr.
struct Print {
    text: bool,
}

impl Hook for Print {
    fn on_event(&self, event: &Event) {
        match event {
            Event::TextDelta(text) if self.text => {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
            Event::ToolStart(call) => match call.arguments["command"].as_str() {
                Some(command) => eprintln!("$ {command}"),
                None => eprintln!("[{}]", call.name),
            },
            Event::Compacted {
                tokens_before,
                tokens_after,
            } => eprintln!("[context summarised: {tokens_before} -> {tokens_after} tokens]"),
            _ => {}
        }
    }
}

/// Run the bare loop with these command-line arguments (without the program
/// name and without `--minimal`).
pub fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let args = Args::parse_from(std::iter::once("octos --minimal".to_string()).chain(args));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(chat(args))
}

async fn chat(args: Args) -> Result<()> {
    let mut agent = Agent::new(Arc::new(LlmModel(provider(&args)?)));
    agent.compaction.context_tokens = args.context_window;
    for tool in &args.tools {
        match tool.as_str() {
            "bash" => agent.tools.push(Arc::new(bash::Bash)),
            "read" => agent.tools.push(Arc::new(files::Read)),
            "write" => agent.tools.push(Arc::new(files::Write)),
            "edit" => agent.tools.push(Arc::new(files::Edit)),
            "none" => {}
            other => bail!("unknown tool `{other}`; available: bash, read, write, edit, none"),
        }
    }
    for spec in &args.ext {
        agent = agent.with_extension(&*ext::load(spec)?);
    }
    agent.hooks.push(Arc::new(Print { text: !args.json }));

    let cwd = std::env::current_dir().wrap_err("no working directory")?;
    let system = args.system.clone().unwrap_or_else(|| {
        format!(
            "You are octos in minimal mode, working in {}. Use the tools you have to inspect \
             and change things; verify before you claim. Answer briefly.",
            cwd.display()
        )
    });
    let mut session = vec![Message::system(system)];
    let mut total = TokenUsage::default();

    let cancel = CancellationToken::new();
    let on_interrupt = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_interrupt.cancel();
        }
    });

    let mut lines = std::io::stdin().lock().lines();
    let mut next = || match &args.message {
        Some(message) => Some(message.clone()),
        None => lines.next().and_then(|line| line.ok()),
    };
    while let Some(prompt) = next() {
        if prompt.trim().is_empty() {
            continue;
        }
        let run = agent.run(&mut session, vec![Message::user(prompt)], &cancel);
        let out = run.await;
        total.input_tokens += out.usage.input_tokens;
        total.output_tokens += out.usage.output_tokens;
        total.cache_read_tokens += out.usage.cache_read_tokens;
        if let Some(error) = out.error {
            return Err(error);
        }
        let answer = out.messages.iter().rev();
        let answer = answer
            .filter(|message| message.role == MessageRole::Assistant)
            .map(|message| message.content.as_str())
            .next()
            .unwrap_or_default();
        if args.json {
            let line = serde_json::json!({
                "text": answer,
                "input_tokens": out.usage.input_tokens,
                "cached_input_tokens": out.usage.cache_read_tokens,
                "output_tokens": out.usage.output_tokens,
            });
            println!("{line}");
        } else {
            println!();
        }
        if out.end == RunEnd::Cancelled {
            bail!("interrupted");
        }
        if args.message.is_some() {
            break;
        }
    }
    eprintln!(
        "[tokens: {} in, {} cached, {} out]",
        total.input_tokens, total.cache_read_tokens, total.output_tokens
    );
    Ok(())
}

/// The model endpoint, from the arguments and the environment alone.
fn provider(args: &Args) -> Result<Arc<dyn LlmProvider>> {
    let anthropic = args.api_type == "anthropic";
    let default_env = if anthropic {
        "ANTHROPIC_API_KEY"
    } else {
        "OPENAI_API_KEY"
    };
    let key_env = args.api_key_env.as_deref().unwrap_or(default_env);
    let key = std::env::var(key_env)
        .wrap_err_with(|| format!("the API key is read from ${key_env}, which is not set"))?;
    let from_env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let model = args.model.clone().or_else(|| from_env("OCTOS_MODEL"));
    let Some(model) = model else {
        bail!("no model: pass --model or set $OCTOS_MODEL");
    };
    let base_url = args.base_url.clone().or_else(|| from_env("OCTOS_BASE_URL"));
    Ok(if anthropic {
        let provider = AnthropicProvider::new(key, model);
        Arc::new(match base_url {
            Some(url) => provider.with_base_url(url),
            None => provider,
        })
    } else {
        let provider = OpenAIProvider::new(key, model);
        Arc::new(match base_url {
            Some(url) => provider.with_base_url(url),
            None => provider,
        })
    })
}

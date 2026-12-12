//! octos with nothing attached.
//!
//! The kernel loop, one model and a shell tool: no profile, no stored
//! sessions or memory, no skills, no MCP, no approval and no budgets. A model
//! request that fails for a passing reason is tried again a few times.
//! `--tools` and `--ext` attach the few optional pieces `octos-kernel` has.
//! `--driver` hands the session to an external agent program instead of the
//! loop here; see the rest of this crate.
//! Everything else octos does is added around the same loop by the full
//! binary; this is what is left when none of it is loaded. `octos --minimal`
//! (or `--bare`) hands over to [`run`] before anything else is set up.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use eyre::{Result, WrapErr, bail};
use octos_kernel::{
    Agent, AnthropicProvider, CancellationToken, LlmModel, LlmProvider, Message, OpenAIProvider,
    ReasoningEffort, RetryProvider, extensions, tools,
};
use tokio::io::AsyncBufReadExt;

use crate::{Event, Failed, KernelSession, Session, Sink, Start};

/// octos with nothing attached: the loop, a model and a shell tool.
///
/// Options you always pass can go in ~/.octos/minimal.args, one a line as
/// on the command line (`--model NAME`); `#` starts a comment. An option
/// given on the command line replaces the same option of the file; a switch
/// of the file, such as `--json`, stays on.
#[derive(Parser)]
#[command(name = "octos --minimal", version)]
struct Args {
    /// Model id, as the endpoint names it. Default: $OCTOS_MODEL, else
    /// $OPENAI_MODEL or $ANTHROPIC_MODEL, by `--api-type`.
    #[arg(long)]
    model: Option<String>,
    /// Endpoint base URL. Default: $OCTOS_BASE_URL, else $OPENAI_BASE_URL or
    /// $ANTHROPIC_BASE_URL, by `--api-type`, else the API's own.
    #[arg(long)]
    base_url: Option<String>,
    /// Wire protocol of the endpoint.
    #[arg(long, default_value = "openai", value_parser = ["openai", "anthropic"])]
    api_type: String,
    /// Environment variable holding the API key. Default: OPENAI_API_KEY or
    /// ANTHROPIC_API_KEY, by `--api-type`.
    #[arg(long)]
    api_key_env: Option<String>,
    /// What runs the session: `kernel`, the loop in this process, or an
    /// external agent program, one of claude, codex, pi, dsh. An external program
    /// uses its own model, tools and login; of the options here only
    /// --model, --resume, --driver-arg, --json and --message apply to it.
    #[arg(long, default_value = "kernel")]
    driver: String,
    /// Extra argument for the external program, passed as it is. Repeatable.
    #[arg(long, allow_hyphen_values = true)]
    driver_arg: Vec<String>,
    /// Continue the external program's session with this id (printed with --json).
    #[arg(long)]
    resume: Option<String>,
    /// Tools to load, comma separated: bash, read, write, edit. `none` loads no tool.
    #[arg(long, default_value = "bash", value_delimiter = ',')]
    tools: Vec<String>,
    /// Extensions to attach, comma separated. `approve` asks on the terminal
    /// before each tool call; `turns=N` ends a run after N turns; `save=FILE`
    /// appends every message to FILE as JSON lines. None by default.
    #[arg(long, value_delimiter = ',')]
    ext: Vec<String>,
    /// Keep the session in FILE: what the file holds is continued, and what
    /// follows is appended to it, one JSON object a line.
    #[arg(long, value_name = "FILE")]
    session: Option<String>,
    /// An MCP server to start and take tools from, as NAME=COMMAND; its tools
    /// are named mcp__NAME__TOOL. Repeatable.
    #[arg(long, value_name = "NAME=COMMAND")]
    mcp: Vec<String>,
    /// A directory of skills: each subdirectory with a SKILL.md is listed
    /// to the model by name and description, to read when it applies.
    #[arg(long, value_name = "DIR")]
    skills: Option<std::path::PathBuf>,
    /// Replaces the built-in system prompt.
    #[arg(long)]
    system: Option<String>,
    /// Context window of the model in tokens; the session is summarised
    /// before a request that would not fit.
    #[arg(long, default_value_t = 128_000)]
    context_window: u32,
    /// How much the model reasons before it answers, where the model has such
    /// a setting: none, low, medium, high or max. Default: the model's own.
    #[arg(long, value_parser = effort)]
    effort: Option<ReasoningEffort>,
    /// The most tokens one reply may take. Default: 8192 on the OpenAI
    /// protocol, the model's own limit on the Anthropic one.
    #[arg(long)]
    max_output_tokens: Option<u32>,
    /// Print one JSON object with the answer and token counts instead of
    /// streaming text. A message that fails prints one with the error and the
    /// tokens it used.
    #[arg(long)]
    json: bool,
    /// One message to answer. Without it, each line of standard input is a message.
    #[arg(short, long, allow_hyphen_values = true)]
    message: Option<String>,
}

/// Reads `--effort` by the names the request configuration itself uses.
fn effort(name: &str) -> Result<ReasoningEffort, serde_json::Error> {
    serde_json::from_value(name.into())
}

/// Prints a session as it happens: answer text to stdout, the rest to stderr.
/// On a terminal the model's reasoning is shown too, dimmed; `thinking` tells
/// whether the dimmed text is still open.
fn print(event: Event, text: bool, thinking: &AtomicBool) {
    if let Event::Reasoning(delta) = &event {
        if text && std::io::stderr().is_terminal() {
            if !thinking.swap(true, Ordering::Relaxed) {
                eprint!("\x1b[2m");
            }
            eprint!("{delta}");
        }
        return;
    }
    end_thinking(thinking);
    match event {
        Event::Text(delta) if text => {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
        Event::ToolStart { name, input } => match (input["command"].as_str(), &input["job"]) {
            (Some(command), _) => eprintln!("$ {command}"),
            (None, serde_json::Value::Number(job)) => eprintln!("[job {job}]"),
            (None, _) => eprintln!("[{name}]"),
        },
        Event::Notice(notice) => eprintln!("[{notice}]"),
        _ => {}
    }
}

/// Close the dimmed reasoning text, if it is open.
fn end_thinking(thinking: &AtomicBool) {
    if thinking.swap(false, Ordering::Relaxed) {
        eprintln!("\x1b[0m");
    }
}

/// Run the bare loop with these command-line arguments (without the program
/// name and without `--minimal`).
pub fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let given: Vec<String> = args.into_iter().collect();
    let name = std::iter::once("octos --minimal".to_string());
    let args = Args::parse_from(name.chain(defaults(&given)?).chain(given.clone()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let done = runtime.block_on(chat(args));
    // A read of standard input may still be waiting on its own thread.
    runtime.shutdown_background();
    done
}

/// The options in `~/.octos/minimal.args`, if there is such a file: on each
/// line an option and, after the first space or `=`, its value. Options that are
/// among `given`, the command line's own, are left out.
fn defaults(given: &[String]) -> Result<Vec<String>> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(Vec::new());
    };
    let path = std::path::Path::new(&home).join(".octos/minimal.args");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("cannot read {}", path.display()));
        }
    };
    let mut options = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let ends = |c: char| c.is_whitespace() || c == '=';
        let (option, value) = line.split_once(ends).unwrap_or((line, ""));
        let same = |arg: &String| arg.split('=').next() == Some(option);
        if given.iter().any(same) {
            continue;
        }
        options.push(option.to_string());
        if !value.trim().is_empty() {
            options.push(value.trim().to_string());
        }
    }
    Ok(options)
}

async fn chat(args: Args) -> Result<()> {
    let text = !args.json;
    let thinking = Arc::new(AtomicBool::new(false));
    let shown = thinking.clone();
    let sink: Sink = Arc::new(move |event| print(event, text, &shown));
    // A person typing messages gets a prompt, where they will see it; a pipe
    // gets none.
    let asks =
        args.message.is_none() && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut session: Box<dyn Session> = match args.driver.as_str() {
        "kernel" => {
            let mut agent = agent(&args)?;
            let mut messages = vec![system(&args)?];
            if let Some(file) = &args.session {
                if args.ext.contains(&format!("save={file}")) {
                    bail!(
                        "--session {file} already saves to that file; leave out --ext save={file}"
                    );
                }
                messages.extend(extensions::saved(file)?);
                agent = agent.with_extension(&*extensions::load(&format!("save={file}"))?);
            }
            for server in &args.mcp {
                agent = agent.with_extension(&crate::mcp::start(server).await?);
            }
            Box::new(KernelSession::new(agent, messages, sink))
        }
        // Another program's agent: it brings its own model, tools and rules.
        driver => {
            let start = Start {
                resume: args.resume.clone(),
                model: args.model.clone(),
                args: args.driver_arg.clone(),
                ..Start::default()
            };
            crate::cli::start(driver, start, sink)?
        }
    };
    let mut total = (0, 0);
    let mut answered = false;

    // Ctrl-C ends the program while it waits for a message, and stops the
    // work while a message is being answered.
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    loop {
        if asks {
            eprint!("> ");
        }
        let prompt = match &args.message {
            Some(message) => message.clone(),
            None => tokio::select! {
                line = lines.next_line() => match line? {
                    Some(line) => line,
                    // Standard input ended before any message: nothing ran.
                    None if !answered => {
                        bail!("no message: pass --message or write one per line to standard input")
                    }
                    None => break,
                },
                _ = tokio::signal::ctrl_c() => break,
            },
        };
        if prompt.trim().is_empty() {
            if args.message.is_some() {
                bail!("no message: --message is empty");
            }
            continue;
        }
        let cancel = CancellationToken::new();
        let reply = {
            let answer = session.send(&prompt, &cancel);
            tokio::pin!(answer);
            tokio::select! {
                reply = &mut answer => reply,
                _ = tokio::signal::ctrl_c() => {
                    cancel.cancel();
                    // A second Ctrl-C does not wait for the work to wind down.
                    tokio::select! {
                        reply = &mut answer => reply,
                        _ = tokio::signal::ctrl_c() => bail!("interrupted"),
                    }
                }
            }
        };
        end_thinking(&thinking);
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                if let (true, Some(failed)) = (args.json, error.downcast_ref::<Failed>()) {
                    let line = serde_json::json!({
                        "error": failed.to_string(),
                        "input_tokens": failed.reply.input_tokens,
                        "cache_read_tokens": failed.reply.cache_read_tokens,
                        "output_tokens": failed.reply.output_tokens,
                    });
                    println!("{line}");
                }
                return Err(error);
            }
        };
        answered = true;
        total.0 += reply.input_tokens;
        total.1 += reply.output_tokens;
        if args.json {
            let line = serde_json::json!({
                "text": reply.text,
                "input_tokens": reply.input_tokens,
                "cache_read_tokens": reply.cache_read_tokens,
                "output_tokens": reply.output_tokens,
                "session": session.id(),
            });
            println!("{line}");
        } else {
            println!();
        }
        if reply.cancelled {
            bail!("interrupted");
        }
        if args.message.is_some() {
            break;
        }
    }
    eprintln!("[tokens: {} in, {} out]", total.0, total.1);
    Ok(())
}

/// The kernel loop with the tools and extensions the arguments name.
fn agent(args: &Args) -> Result<Agent<'static>> {
    let mut agent = Agent::new(Arc::new(LlmModel(provider(args)?)));
    agent.compaction.context_tokens = args.context_window;
    agent.chat.reasoning_effort = args.effort;
    let anthropic = args.api_type == "anthropic";
    agent.chat.max_tokens = args.max_output_tokens.or((!anthropic).then_some(8192));
    // Each tool once, in the order given.
    let mut tools: Vec<&String> = Vec::new();
    for tool in &args.tools {
        if !tools.contains(&tool) {
            tools.push(tool);
        }
    }
    for tool in &tools {
        match tool.as_str() {
            "bash" => {
                let cwd = std::env::current_dir().unwrap_or_default();
                let asks = args.ext.iter().any(|ext| ext == "approve");
                let without = if asks {
                    "a sandbox"
                } else {
                    "approval or sandbox"
                };
                eprintln!("[minimal] bash runs without {without} in {}", cwd.display());
                // Someone at the keyboard is not kept waiting for a long
                // command; a single message has nothing else to do meanwhile.
                agent.tools.push(Arc::new(match args.message {
                    Some(_) => tools::Bash::default(),
                    None => tools::Bash::yielding(std::time::Duration::from_secs(10)),
                }));
            }
            "read" => agent.tools.push(Arc::new(tools::Read)),
            "write" => agent.tools.push(Arc::new(tools::Write)),
            "edit" => agent.tools.push(Arc::new(tools::Edit)),
            "none" => {}
            other => bail!("unknown tool `{other}`; available: bash, read, write, edit, none"),
        }
    }
    for spec in &args.ext {
        agent = agent.with_extension(&*extensions::load(spec)?);
    }
    Ok(agent)
}

/// The system message: the prompt, then the project's own instructions. They
/// are the nearest `AGENTS.md`, from the working directory upwards.
fn system(args: &Args) -> Result<Message> {
    let cwd = std::env::current_dir().wrap_err("no working directory")?;
    let mut prompt = args.system.clone().unwrap_or_else(|| {
        format!(
            "You are octos in minimal mode, working in {}. Use the tools you have to inspect \
             and change things; verify before you claim. Answer briefly.",
            cwd.display()
        )
    });
    let mut found = cwd.ancestors().map(|dir| dir.join("AGENTS.md"));
    if let Some(path) = found.find(|path| path.is_file()) {
        let rules = std::fs::read_to_string(&path)
            .wrap_err_with(|| format!("cannot read {}", path.display()))?;
        eprintln!("[minimal] project instructions from {}", path.display());
        prompt.push_str(&format!(
            "\n\nProject instructions, from {}:\n\n{rules}",
            path.display()
        ));
    }
    if let Some(dir) = &args.skills {
        prompt.push_str(&skills(dir)?);
    }
    Ok(Message::system(prompt))
}

/// The skills under `dir`, one line each: the name and description from the
/// front matter of its SKILL.md, and where the file is.
fn skills(dir: &std::path::Path) -> Result<String> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).wrap_err_with(|| format!("no {}", dir.display()))? {
        let file = entry?.path().join("SKILL.md");
        if file.is_file() {
            files.push(file);
        }
    }
    if files.is_empty() {
        bail!(
            "no skill (a directory with a SKILL.md) in {}",
            dir.display()
        );
    }
    files.sort();
    let mut list =
        String::from("\n\nSkills. When a task matches one, read its file first and follow it:\n");
    for file in files {
        let text = std::fs::read_to_string(&file)
            .wrap_err_with(|| format!("cannot read {}", file.display()))?;
        // The front matter: the lines between a first line `---` and the next.
        let mut lines = text.lines();
        let opened = lines.next().map(str::trim) == Some("---");
        let head: Vec<&str> = lines
            .by_ref()
            .take_while(|line| line.trim() != "---")
            .collect();
        let closed = opened && text.lines().skip(1).any(|line| line.trim() == "---");
        let field = |name: &str| {
            let at = head.iter().position(|line| line.starts_with(name))?;
            let value = head[at][name.len()..].trim();
            // A block (`>-`, `|`) has its text on the indented lines below.
            let value = match value.starts_with(['>', '|']) {
                true => {
                    let below = head[at + 1..]
                        .iter()
                        .take_while(|line| line.starts_with(' '));
                    below.map(|line| line.trim()).collect::<Vec<_>>().join(" ")
                }
                false => value.trim_matches(['"', '\'']).to_string(),
            };
            (!value.is_empty()).then_some(value)
        };
        let (true, Some(name), Some(description)) = (closed, field("name:"), field("description:"))
        else {
            bail!(
                "{} needs front matter with a name and a description",
                file.display()
            );
        };
        list.push_str(&format!("- {name}: {description} ({})\n", file.display()));
    }
    Ok(list)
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
    // octos' own variable first, then the one the API's own tools read, so a
    // harness that sets only the standard variables needs no wrapper.
    let standard = if anthropic { "ANTHROPIC" } else { "OPENAI" };
    let from_env = |name: &str| {
        [format!("OCTOS_{name}"), format!("{standard}_{name}")]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    };
    let model = args.model.clone().or_else(|| from_env("MODEL"));
    let Some(model) = model else {
        bail!("no model: pass --model or set $OCTOS_MODEL or ${standard}_MODEL");
    };
    let base_url = args.base_url.clone().or_else(|| from_env("BASE_URL"));
    let provider: Arc<dyn LlmProvider> = if anthropic {
        let provider = AnthropicProvider::new(key, model);
        Arc::new(match base_url {
            Some(url) => provider.with_base_url(url),
            None => provider,
        })
    } else {
        // The context window comes from --context-window, so the model's
        // limits are not looked up: that would be a round trip before the
        // first request. The Anthropic protocol needs them for `max_tokens`.
        let provider = OpenAIProvider::new(key, model);
        let provider = match base_url {
            Some(url) => provider.with_base_url(url),
            None => provider,
        };
        Arc::new(provider.without_model_lookup())
    };
    // A rate limit, a server error or a dropped connection is tried again
    // a few times before the run gives up.
    Ok(Arc::new(RetryProvider::new(provider)))
}

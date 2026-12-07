//! Documentation generator command.

use std::path::PathBuf;

use clap::Args;
use eyre::Result;
use octos_agent::ToolRegistry;

use super::Executable;

/// Generate documentation for tools and providers.
#[derive(Debug, Args)]
pub struct DocsCommand {
    /// Output directory (default: stdout).
    #[arg(short, long)]
    pub output: Option<PathBuf>,
}

impl Executable for DocsCommand {
    fn execute(self) -> Result<()> {
        let content = generate_docs();

        if let Some(dir) = &self.output {
            std::fs::create_dir_all(dir)?;
            let path = dir.join("TOOLS.md");
            std::fs::write(&path, &content)?;
            println!("Documentation written to {}", path.display());
        } else {
            print!("{content}");
        }
        Ok(())
    }
}

fn generate_docs() -> String {
    use std::fmt::Write as _;

    let mut out = String::from("# octos Documentation\n\n## Tools\n\n");
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let registry = ToolRegistry::with_builtins(&cwd);
    // Reference documentation covers all authorized capabilities, including
    // tools discovered through the fixed gateway.
    let mut specs: Vec<octos_llm::ToolSpec> = registry
        .catalog_snapshot()
        .into_iter()
        .filter_map(|entry| registry.get(&entry.name))
        .map(|tool| octos_llm::ToolSpec {
            name: tool.name().into(),
            description: tool.description().into(),
            input_schema: tool.input_schema(),
        })
        .collect();
    specs.sort_by(|a, b| a.name.cmp(&b.name));

    for spec in &specs {
        let _ = writeln!(
            out,
            "### `{}`\n\n{}\n\n**Input Schema:**\n\n```json",
            spec.name, spec.description
        );
        if let Ok(pretty) = serde_json::to_string_pretty(&spec.input_schema) {
            out.push_str(&pretty);
        }
        out.push_str("\n```\n\n---\n\n");
    }

    // Providers section
    out.push_str("## Providers\n\n");
    for &(name, env_var, default_model, base_url) in PROVIDERS_LIST {
        let _ = writeln!(
            out,
            "### {name}\n\n- **API Key Env:** `{env_var}`\n- **Default Model:** `{default_model}`"
        );
        if let Some(url) = base_url {
            let _ = writeln!(out, "- **Base URL:** `{url}`");
        }
        out.push('\n');
    }

    out
}

const PROVIDERS_LIST: &[(&str, &str, &str, Option<&str>)] = &[
    (
        "Anthropic",
        "ANTHROPIC_API_KEY",
        "claude-sonnet-4-20250514",
        None,
    ),
    ("OpenAI", "OPENAI_API_KEY", "gpt-4o", None),
    ("Gemini", "GEMINI_API_KEY", "gemini-2.0-flash", None),
    (
        "OpenRouter",
        "OPENROUTER_API_KEY",
        "anthropic/claude-sonnet-4-20250514",
        None,
    ),
    (
        "DeepSeek",
        "DEEPSEEK_API_KEY",
        "deepseek-chat",
        Some("https://api.deepseek.com/v1"),
    ),
    (
        "Groq",
        "GROQ_API_KEY",
        "llama-3.3-70b-versatile",
        Some("https://api.groq.com/openai/v1"),
    ),
    (
        "Moonshot",
        "KIMI_API_KEY",
        "kimi-k2.5",
        Some("https://api.moonshot.ai/v1"),
    ),
    (
        "DashScope",
        "DASHSCOPE_API_KEY",
        "qwen-max",
        Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
    ),
    (
        "MiniMax",
        "MINIMAX_API_KEY",
        "MiniMax-M3",
        Some("https://api.minimax.io/v1"),
    ),
    (
        "MiniMax-CN",
        "MINIMAX_CN_API_KEY",
        "MiniMax-M3",
        Some("https://api.minimaxi.com/v1"),
    ),
    (
        "Zhipu",
        "ZHIPU_API_KEY",
        "glm-4-plus",
        Some("https://open.bigmodel.cn/api/paas/v4"),
    ),
    (
        "Ollama",
        "(none)",
        "llama3.2",
        Some("http://localhost:11434/v1"),
    ),
];

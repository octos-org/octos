use std::sync::Arc;

use eyre::{Result, eyre};
use octos_harness::AgentConfig;
use octos_llm::oasp::OaspProvider;
use octos_llm::{Effort, FallbackProvider, HttpProvider, LlmProvider, NamedProvider, Protocol};
use octos_store::LlmRouteSecret;
use tokio::sync::mpsc;

use super::{Route, Warnings};
use crate::backend::TurnEvent;

pub(crate) async fn build_provider_for_route(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
) -> Result<Arc<dyn LlmProvider>> {
    let resolved = resolve_route(route, model_override)?;
    let http = build_single_http_provider(&resolved, allow_private_urls).await?;
    Ok(Arc::new(http))
}

/// Build a synchronous subagent model lookup map from the session's active
/// primary and fallback routes (reusing the active primary provider whenever
/// the requested model matches it).
pub(super) async fn build_subagent_model_resolver(
    primary_provider: Arc<dyn LlmProvider>,
    primary_model: Option<&str>,
    primary_route: Option<&LlmRouteSecret>,
    fallback_routes: &[LlmRouteSecret],
    allow_private_urls: bool,
) -> octos_harness::SubagentModelResolver {
    let mut providers: std::collections::HashMap<String, Arc<dyn LlmProvider>> =
        std::collections::HashMap::new();
    if let Some(model) = primary_model.map(str::trim).filter(|s| !s.is_empty()) {
        providers.insert(model.to_string(), primary_provider.clone());
    }
    if let Some(route) = primary_route
        && let Some(first) = route.config.models.first()
    {
        providers
            .entry(first.clone())
            .or_insert_with(|| primary_provider.clone());
    }
    const MAX_RESOLVED_MODELS: usize = 8;
    for route in primary_route.into_iter().chain(fallback_routes.iter()) {
        for model in &route.config.models {
            if providers.len() >= MAX_RESOLVED_MODELS {
                break;
            }
            if providers.contains_key(model) {
                continue;
            }
            if let Ok(resolved) =
                build_provider_for_route(Some(route), Some(model), allow_private_urls).await
            {
                providers.insert(model.clone(), resolved);
            }
        }
    }
    Arc::new(move |requested| providers.get(requested).cloned())
}

pub(super) async fn build_single_http_provider(
    route: &Route,
    allow_private_urls: bool,
) -> Result<HttpProvider> {
    if route.protocol == Protocol::Oasp {
        let safe_url = crate::mcp::validate_oasp_endpoint(&route.base_url, allow_private_urls)
            .await
            .map_err(|msg| eyre::eyre!("{msg}"))?;
        return Ok(HttpProvider::new(
            route.protocol,
            &safe_url,
            route.api_key.clone(),
            route.model.clone(),
        )?);
    }
    let client = crate::mcp::build_safe_llm_http_client(&route.base_url, allow_private_urls)
        .await
        .map_err(|msg| eyre::eyre!("{msg}"))?;
    Ok(HttpProvider::new_with_client(
        route.protocol,
        &route.base_url,
        route.api_key.clone(),
        route.model.clone(),
        client,
    )?)
}

pub(super) async fn build_provider(
    primary: &Route,
    backups: &[Route],
    warnings: Warnings,
    allow_private_urls: bool,
) -> Result<(Arc<dyn LlmProvider>, Option<Arc<OaspProvider>>)> {
    let primary_http = build_single_http_provider(primary, allow_private_urls).await?;
    let primary_oasp = primary_http.oasp().cloned();
    if backups.is_empty() {
        return Ok((Arc::new(primary_http), primary_oasp));
    }
    // Fail over non-last routes faster on 429/529; keep full overload retries on the final route.
    let primary = NamedProvider::new(
        primary.label.clone(),
        Arc::new(primary_http.with_overload_retries(2)),
    );
    let mut named = Vec::with_capacity(backups.len());
    for (idx, route) in backups.iter().enumerate() {
        let provider = build_single_http_provider(route, allow_private_urls).await?;
        let provider = if idx + 1 == backups.len() {
            provider
        } else {
            provider.with_overload_retries(2)
        };
        let max_output = octos_llm::model_limits(&catalog_model_id(&route.base_url, &route.model))
            .map(|l| l.max_output_tokens);
        named.push(
            NamedProvider::new(route.label.clone(), Arc::new(provider))
                .with_max_output_tokens(max_output),
        );
    }
    let fp = FallbackProvider::new(primary, named).with_on_failover(move |ev| {
        tracing::warn!(
            from = %ev.from,
            to = %ev.to,
            reason = %ev.reason,
            "LLM primary route failed; switching to backup"
        );
        let events = warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(mpsc::WeakUnboundedSender::upgrade);
        if let Some(events) = events {
            let _ = events.send(TurnEvent::Warning {
                message: format!(
                    "Model route `{}` failed ({}); switched to backup `{}`",
                    ev.from, ev.reason, ev.to
                ),
            });
        }
    });
    Ok((Arc::new(fp), primary_oasp))
}

const BRANCH_SUMMARY_SYSTEM_PROMPT: &str = "\
You summarize an abandoned conversation branch before the user switches to another branch in the same session. \
Produce a dense, factual summary (3 to 6 concise bullets) capturing:\n\
- What approach or investigation was attempted on this branch\n\
- Verified findings, exact file paths, identifiers, or command results\n\
- Dead ends, errors encountered, or open questions left unresolved\n\
Match the user's language. Do not address the user and do not include preamble.";

/// Generate a concise summary of an abandoned session branch using a fresh disposable
/// one-shot provider call so the session's active OASP KV cache is untouched.
pub(crate) async fn generate_branch_summary(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
    abandoned_messages: &[octos_ui_protocol::MessageRecord],
) -> Option<String> {
    use futures::StreamExt as _;
    use octos_llm::{
        Event as LlmEvent, Message as LlmMessage, Options as LlmOptions, Request as LlmRequest,
        Role as LlmRole,
    };

    if abandoned_messages.is_empty() {
        return None;
    }
    let resolved = resolve_route(route, model_override).ok()?;
    let provider = build_single_http_provider(&resolved, allow_private_urls)
        .await
        .ok()?;

    let mut transcript = String::new();
    for msg in abandoned_messages {
        let excerpt = truncate_chars(msg.content.trim(), 1_600);
        transcript.push_str(&format!("[{} #{}]\n{}\n", msg.role, msg.seq, excerpt));
        if !msg.tool_calls.is_empty() {
            for tc in &msg.tool_calls {
                let args_preview = truncate_chars(&tc.arguments.to_string(), 240);
                let out_preview = tc
                    .output
                    .as_deref()
                    .map(|o| truncate_chars(o.trim(), 240))
                    .unwrap_or_default();
                let status = if tc.is_error { "error" } else { "ok" };
                transcript.push_str(&format!(
                    "  tool {}({}) [{}]: {}\n",
                    tc.name, args_preview, status, out_preview
                ));
            }
        }
        transcript.push('\n');
        if transcript.len() > 20_000 {
            transcript.push_str("[... earlier messages truncated ...]\n");
            break;
        }
    }

    let request = LlmRequest {
        system: BRANCH_SUMMARY_SYSTEM_PROMPT.to_string(),
        messages: vec![LlmMessage::text(LlmRole::User, transcript)],
        tools: Vec::new(),
        options: LlmOptions {
            max_output_tokens: 768,
            effort: Some(Effort::Off),
            temperature: Some(0.2),
            ..LlmOptions::default()
        },
        context_id: None,
    };
    let fut = async {
        let mut stream = provider.stream(request);
        let mut text = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(LlmEvent::TextDelta(delta)) => text.push_str(&delta),
                Ok(LlmEvent::Done { blocks, .. }) => {
                    if text.trim().is_empty() {
                        for b in blocks {
                            if let octos_llm::Block::Text { text: t } = b {
                                text.push_str(&t);
                            }
                        }
                    }
                    break;
                }
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        let cleaned = text.trim();
        (!cleaned.is_empty()).then(|| truncate_chars(cleaned, 2_000))
    };
    tokio::time::timeout(std::time::Duration::from_secs(25), fut)
        .await
        .ok()
        .flatten()
}

const FOLLOWUP_SYSTEM_PROMPT: &str = "\
You suggest ONE sharp, concrete follow-up research question the user is most likely to ask next, \
based on the user's question and the assistant's reply. \
Match the user's language (Chinese or English). \
Pick the most insightful open thread, quantitative comparison, structural cause, or next investigative angle. \
Output ONLY the single plain-text question (18-55 Chinese characters or 10-26 English words): \
no quotes, no bullet, no numbering, no prefix, no explanation.";

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    text.chars().skip(total - max_chars).collect()
}

pub(crate) fn sanitize_followup_suggestion(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut s = line.trim();
    for prefix in [
        "- ",
        "* ",
        "• ",
        "1. ",
        "1、",
        "追问：",
        "追问:",
        "建议：",
        "建议:",
        "下一步：",
        "下一步:",
        "Follow-up:",
        "Suggestion:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let s = s
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '「' | '」'))
        .trim();
    let count = s.chars().count();
    if !(6..=220).contains(&count) {
        return None;
    }
    Some(s.to_string())
}

/// Generate a single contextual follow-up prompt using a fresh disposable,
/// ephemeral one-shot provider call so the main session's OASP KV cache is
/// completely untouched.
pub(crate) async fn generate_followup_suggestion(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
    user_prompt: &str,
    assistant_reply: &str,
    deliverables: &[String],
) -> Option<String> {
    use futures::StreamExt as _;
    use octos_llm::{
        Event as LlmEvent, Message as LlmMessage, Options as LlmOptions, Request as LlmRequest,
        Role as LlmRole,
    };

    if assistant_reply.trim().chars().count() < 40 {
        return None;
    }
    let resolved = resolve_route(route, model_override).ok()?;
    let provider = build_single_http_provider(&resolved, allow_private_urls)
        .await
        .ok()?;

    let user_head = truncate_chars(user_prompt.trim(), 400);
    let reply_excerpt = if assistant_reply.chars().count() <= 2400 {
        assistant_reply.trim().to_string()
    } else {
        format!(
            "{}\n...\n{}",
            truncate_chars(assistant_reply.trim(), 900),
            tail_chars(assistant_reply.trim(), 1400)
        )
    };
    let mut prompt = format!("User question:\n{user_head}\n\nAssistant reply:\n{reply_excerpt}");
    if !deliverables.is_empty() {
        prompt.push_str(&format!("\n\nGenerated files: {}", deliverables.join(", ")));
    }
    let req = LlmRequest {
        system: FOLLOWUP_SYSTEM_PROMPT.to_string(),
        messages: vec![LlmMessage::text(LlmRole::User, prompt)],
        tools: Vec::new(),
        options: LlmOptions {
            max_output_tokens: 120,
            temperature: Some(0.45),
            top_p: None,
            top_k: None,
            effort: Some(Effort::Off),
            ephemeral: true,
            ..Default::default()
        },
        context_id: None,
    };

    let collected = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = provider.stream(req);
        let mut out = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(LlmEvent::TextDelta(delta)) => out.push_str(&delta),
                Ok(LlmEvent::Reset) => out.clear(),
                Ok(LlmEvent::Done { blocks, .. }) => {
                    if out.trim().is_empty() {
                        for b in blocks {
                            if let octos_llm::Block::Text { text } = b {
                                out.push_str(&text);
                            }
                        }
                    }
                    break;
                }
                Err(_) => return None,
                _ => {}
            }
        }
        Some(out)
    })
    .await
    .ok()??;

    sanitize_followup_suggestion(&collected)
}

const SESSION_TITLE_SYSTEM_PROMPT: &str = "\
You write concise, accurate chat session titles that capture the real topic of the conversation.\n\
Rules:\n\
- Output ONLY the title on one plain-text line — no quotes, no markdown, no numbering, no prefix like \"Title:\" or \"标题：\", no trailing period.\n\
- Use the same language as the user's message: 8-18 Chinese characters for Chinese, or 3-7 words for English.\n\
- Name the concrete subject, entity, or question being discussed (using the user's question, the assistant's substantive answer, and any report/source titles).\n\
- NEVER use opening caveats, meta-commentary, generic headings (e.g. \"Summary\", \"先说明前提\", \"核心结论\"), raw filenames, or hex hashes.";

/// Generate an accurate, concise session title from the conversation's real
/// substance using a fast ephemeral no-reasoning LLM call.
pub(crate) async fn generate_session_title(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    allow_private_urls: bool,
    user_prompts: &[String],
    assistant_reply: &str,
    source_titles: &[String],
    deliverables: &[String],
) -> Option<String> {
    use futures::StreamExt as _;
    use octos_llm::{
        Event as LlmEvent, Message as LlmMessage, Options as LlmOptions, Request as LlmRequest,
        Role as LlmRole,
    };

    if assistant_reply.trim().chars().count() < 16 && user_prompts.is_empty() {
        return None;
    }
    let resolved = resolve_route(route, model_override).ok()?;
    let provider = build_single_http_provider(&resolved, allow_private_urls)
        .await
        .ok()?;

    let mut prompt = String::new();
    if !user_prompts.is_empty() {
        prompt.push_str("User message(s):\n");
        for (idx, u) in user_prompts.iter().take(2).enumerate() {
            let trimmed = truncate_chars(u.trim(), 320);
            if !trimmed.is_empty() {
                prompt.push_str(&format!("{}. {trimmed}\n", idx + 1));
            }
        }
    }
    if !source_titles.is_empty() {
        let joined = source_titles
            .iter()
            .take(4)
            .map(|s| truncate_chars(s.trim(), 80))
            .collect::<Vec<_>>()
            .join("; ");
        if !joined.is_empty() {
            prompt.push_str(&format!("\nActive sources: {joined}\n"));
        }
    }
    if !deliverables.is_empty() {
        let names = deliverables
            .iter()
            .take(4)
            .filter_map(|p| p.rsplit(['/', '\\']).next())
            .collect::<Vec<_>>()
            .join(", ");
        if !names.is_empty() {
            prompt.push_str(&format!("Deliverable files: {names}\n"));
        }
    }
    let reply_trimmed = assistant_reply.trim();
    if !reply_trimmed.is_empty() {
        let reply_excerpt = if reply_trimmed.chars().count() <= 1800 {
            reply_trimmed.to_string()
        } else {
            format!(
                "{}\n...\n{}",
                truncate_chars(reply_trimmed, 1200),
                tail_chars(reply_trimmed, 500)
            )
        };
        prompt.push_str(&format!("\nAssistant response:\n{reply_excerpt}"));
    }

    let req = LlmRequest {
        system: SESSION_TITLE_SYSTEM_PROMPT.to_string(),
        messages: vec![LlmMessage::text(LlmRole::User, prompt)],
        tools: Vec::new(),
        options: LlmOptions {
            max_output_tokens: 64,
            temperature: Some(0.2),
            top_p: None,
            top_k: None,
            effort: Some(Effort::Off),
            ephemeral: true,
            ..Default::default()
        },
        context_id: None,
    };

    let collected = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut stream = provider.stream(req);
        let mut out = String::new();
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(LlmEvent::TextDelta(delta)) => out.push_str(&delta),
                Ok(LlmEvent::Reset) => out.clear(),
                Ok(LlmEvent::Done { blocks, .. }) => {
                    if out.trim().is_empty() {
                        for b in blocks {
                            if let octos_llm::Block::Text { text } = b {
                                out.push_str(&text);
                            }
                        }
                    }
                    break;
                }
                Err(_) => return None,
                _ => {}
            }
        }
        Some(out)
    })
    .await
    .ok()??;

    crate::session_title::sanitize_llm_session_title(&collected)
}

pub fn parse_protocol(provider: &str) -> (Protocol, &'static str, &'static [&'static str]) {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai-responses" | "openai_responses" | "responses" => (
            Protocol::OpenAiResponses,
            "https://api.openai.com/v1",
            &["OPENAI_API_KEY"],
        ),
        "anthropic" | "claude" => (
            Protocol::Anthropic,
            "https://api.anthropic.com",
            &["ANTHROPIC_API_KEY"],
        ),
        "gemini" | "google" => (
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
            &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        ),
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini" => (
            Protocol::VertexGemini,
            "https://aiplatform.googleapis.com",
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
        ),
        "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => (
            Protocol::VertexAnthropic,
            "https://aiplatform.googleapis.com",
            &["VERTEX_SA_JSON", "GOOGLE_APPLICATION_CREDENTIALS"],
        ),
        // Only its own key: the key of another service is not sent to
        // whatever address an OASP route names.
        "oasp" => (
            Protocol::Oasp,
            "ws://127.0.0.1:8000/v1/oasp/ws",
            &["OASP_API_KEY"],
        ),
        "gaac" | "gaac-http" | "gaac_http" => (
            Protocol::OpenAi,
            "https://infer.gaac.cloud/v1",
            &["GAAC_API_KEY"],
        ),
        "gaac-oasp" | "gaac_oasp" => (
            Protocol::Oasp,
            "wss://infer.gaac.cloud/v1/oasp/ws",
            &["GAAC_API_KEY"],
        ),
        "nodecode" => (
            Protocol::OpenAi,
            "https://api.nodecode.ai/v1",
            &["NODECODE_API_KEY"],
        ),
        "hopscotch" => (
            Protocol::OpenAi,
            "https://api.hopscotchlabs.ai/v1",
            &["HOPSCOTCH_API_KEY"],
        ),
        "martllm" => (
            Protocol::OpenAi,
            "https://api.martllm.com/v1",
            &["MARTLLM_API_KEY"],
        ),
        "trustedrouter" => (
            Protocol::OpenAi,
            "https://api.trustedrouter.com/v1",
            &["TRUSTEDROUTER_API_KEY"],
        ),
        "scrokroad" => (
            Protocol::OpenAi,
            "https://api.scrokroad.com/v1",
            &["SCROKROAD_API_KEY"],
        ),
        "aiapi-network" => (
            Protocol::OpenAi,
            "https://api.aiapi.network/v1",
            &["AIAPI_NETWORK_API_KEY"],
        ),
        _ => (
            Protocol::OpenAi,
            "https://api.openai.com/v1",
            &["OPENAI_API_KEY"],
        ),
    }
}

/// Providers whose environment credentials are strictly scoped to their
/// built-in default endpoint (never falling back to `OCTOS_API_KEY` or
/// leaking to custom `base_url` overrides).
pub fn is_dedicated_env_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "gaac"
            | "gaac-http"
            | "gaac_http"
            | "gaac-oasp"
            | "gaac_oasp"
            | "nodecode"
            | "hopscotch"
            | "martllm"
            | "trustedrouter"
            | "scrokroad"
            | "aiapi-network"
    )
}

pub fn is_provider_default_url(provider: &str, base_url: &str) -> bool {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" => trimmed.eq_ignore_ascii_case("https://api.openai.com/v1"),
        "openai-responses" | "openai_responses" | "responses" => {
            trimmed.eq_ignore_ascii_case("https://api.openai.com/v1")
                || trimmed.eq_ignore_ascii_case("https://api.openai.com/v1/responses")
        }
        "anthropic" | "claude" => {
            trimmed.eq_ignore_ascii_case("https://api.anthropic.com")
                || trimmed.eq_ignore_ascii_case("https://api.anthropic.com/v1")
        }
        "gemini" | "google" => {
            trimmed.eq_ignore_ascii_case("https://generativelanguage.googleapis.com/v1beta")
                || trimmed
                    .eq_ignore_ascii_case("https://generativelanguage.googleapis.com/v1beta/openai")
        }
        "vertex" | "vertex-ai" | "vertex_ai" | "vertexai" | "vertex-gemini" | "vertex_gemini"
        | "vertex-anthropic" | "vertex_anthropic" | "vertex-claude" | "vertex_claude" => {
            url::Url::parse(trimmed).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_none()
                    && url
                        .host_str()
                        .is_some_and(octos_llm::vertex::is_vertex_host)
            })
        }
        "oasp" => trimmed.eq_ignore_ascii_case("ws://127.0.0.1:8000/v1/oasp/ws"),
        "gaac" | "gaac-http" | "gaac_http" => {
            trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud/v1")
        }
        "gaac-oasp" | "gaac_oasp" => {
            trimmed.eq_ignore_ascii_case("wss://infer.gaac.cloud/v1/oasp/ws")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud")
                || trimmed.eq_ignore_ascii_case("https://infer.gaac.cloud/v1")
        }
        "nodecode" => trimmed.eq_ignore_ascii_case("https://api.nodecode.ai/v1"),
        "hopscotch" => trimmed.eq_ignore_ascii_case("https://api.hopscotchlabs.ai/v1"),
        "martllm" => trimmed.eq_ignore_ascii_case("https://api.martllm.com/v1"),
        "trustedrouter" => trimmed.eq_ignore_ascii_case("https://api.trustedrouter.com/v1"),
        "scrokroad" => trimmed.eq_ignore_ascii_case("https://api.scrokroad.com/v1"),
        "aiapi-network" => trimmed.eq_ignore_ascii_case("https://api.aiapi.network/v1"),
        _ => false,
    }
}

pub(super) fn resolve_route(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
) -> Result<Route> {
    resolve_route_with_env(route, model_override, |k| std::env::var(k).ok())
}

pub(super) fn resolve_route_with_env(
    route: Option<&LlmRouteSecret>,
    model_override: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Route> {
    if let Some(route) = route {
        let (protocol, default_url, env_keys) = parse_protocol(&route.config.provider);
        let base_url = if route.config.base_url.trim().is_empty() {
            default_url
        } else {
            route.config.base_url.trim()
        };
        let model = model_override
            .filter(|m| !m.trim().is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| route.config.models.first().cloned())
            .ok_or_else(|| eyre!("no model configured for LLM route `{}`", route.config.label))?;
        let allow_env_fallback = is_provider_default_url(&route.config.provider, base_url);
        let api_key = route
            .api_key
            .clone()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| {
                if allow_env_fallback {
                    resolve_provider_env_key_with(
                        &route.config.provider,
                        base_url,
                        protocol,
                        env_keys,
                        &env,
                    )
                } else {
                    None
                }
            });
        return Ok(Route {
            label: format!("{}/{model}", route.config.label),
            protocol,
            base_url: base_url.to_string(),
            api_key,
            model,
        });
    }

    // Env fallback when no stored LLM route exists yet.
    let provider_name = env("OCTOS_PROVIDER").unwrap_or_else(|| "openai".into());
    let (protocol, default_url, env_keys) = parse_protocol(&provider_name);
    let base_url = env("OCTOS_BASE_URL")
        .or_else(|| match protocol {
            Protocol::Oasp => None,
            _ => env("OPENAI_BASE_URL"),
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_url.to_string());
    let api_key =
        resolve_provider_env_key_with(&provider_name, &base_url, protocol, env_keys, &env);
    let model = model_override
        .filter(|m| !m.trim().is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| env("OCTOS_MODEL").filter(|s| !s.trim().is_empty()))
        .ok_or_else(|| {
            eyre!(
                "no LLM route configured; add one via `octos init` / profile settings or set OCTOS_MODEL + API key"
            )
        })?;
    Ok(Route {
        label: format!("{provider_name}/{model}"),
        protocol,
        base_url,
        api_key,
        model,
    })
}

pub(super) fn resolve_env_key_with(
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    env("OCTOS_API_KEY")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            env_keys
                .iter()
                .find_map(|k| env(k).filter(|v| !v.trim().is_empty()))
        })
}

/// Resolve host-process environment credentials. For trusted host Vertex AI
/// env vars (`GOOGLE_APPLICATION_CREDENTIALS` / `VERTEX_SA_JSON`), allow
/// bounded local file reads while keeping user-supplied DB `route.api_key`
/// strictly JSON-only inside `HttpProvider::new`.
pub(super) fn resolve_env_key_for_protocol_with(
    protocol: Protocol,
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let raw = resolve_env_key_with(env_keys, env)?;
    if matches!(protocol, Protocol::VertexGemini | Protocol::VertexAnthropic) {
        octos_llm::vertex::load_credential_json(&raw).ok()
    } else {
        Some(raw)
    }
}

/// Resolve host-process environment credentials for `provider` targeting `base_url`.
/// For dedicated providers (`gaac`, `gaac-oasp`, and new third-party OpenAI-compatible
/// families), only their dedicated env vars are consulted and only when `base_url`
/// matches the provider default endpoint (never `OCTOS_API_KEY`).
pub(super) fn resolve_provider_env_key_with(
    provider: &str,
    base_url: &str,
    protocol: Protocol,
    env_keys: &[&str],
    env: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let dedicated = is_dedicated_env_provider(provider);
    if dedicated && !is_provider_default_url(provider, base_url) {
        return None;
    }
    if dedicated || protocol == Protocol::Oasp {
        return env_keys
            .iter()
            .find_map(|k| env(k).filter(|v| !v.trim().is_empty()));
    }
    resolve_env_key_for_protocol_with(protocol, env_keys, env)
}

pub use octos_llm::catalog_model_id;

/// Resolve the deployment before the harness budgets or trims the first prompt.
/// Embedded providers can leave model selection to the caller.
pub(super) async fn turn_config(
    provider: &dyn LlmProvider,
    model: Option<&str>,
    effort: Option<Effort>,
) -> AgentConfig {
    let provider_limits = provider.model_limits().await;
    let catalog_limits = model.and_then(octos_llm::model_limits);
    let limits = provider_limits.or(catalog_limits).unwrap_or_default();
    let mut context_window = limits.context_window;
    if let Some(raw) = std::env::var("OCTOS_CONTEXT_WINDOW")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(v) = raw.parse::<usize>()
        && v > 0
    {
        context_window = v;
    }
    let mut max_output_tokens = limits
        .max_output_for_effort(effort)
        .min(limits.default_max_output_tokens_for_window(context_window));
    if let Some(raw) = std::env::var("OCTOS_MAX_OUTPUT_TOKENS")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(v) = raw.parse::<u32>()
        && v > 0
    {
        max_output_tokens = v;
    }
    let mut config = AgentConfig {
        context_window,
        max_output_tokens_cap: Some(limits.max_output_tokens),
        ..AgentConfig::default()
    };
    config.model.max_output_tokens = max_output_tokens;
    config.model.effort = effort;
    config
}

/// Resolve per-turn `(context_window, max_output_tokens)` from `AgentConfig` defaults,
/// compiled `model_catalog.json` limits, and optional `OCTOS_CONTEXT_WINDOW` /
/// `OCTOS_MAX_OUTPUT_TOKENS` server overrides.
#[allow(dead_code)]
pub(super) fn resolve_turn_limits(
    resolved_model: Option<&str>,
    env_context_window: Option<&str>,
    env_max_output_tokens: Option<&str>,
) -> (usize, u32) {
    let defaults = AgentConfig::default();
    let catalog_limits = resolved_model.and_then(octos_llm::model_limits);
    let mut context_window = catalog_limits.map_or(defaults.context_window, |l| l.context_window);
    if let Some(raw) = env_context_window.map(str::trim).filter(|s| !s.is_empty()) {
        match raw.parse::<usize>() {
            Ok(v) if v > 0 => context_window = v,
            _ => tracing::warn!(
                value = raw,
                "ignoring invalid OCTOS_CONTEXT_WINDOW; expected positive integer"
            ),
        }
    }
    let mut max_output_tokens = catalog_limits.map_or(defaults.model.max_output_tokens, |l| {
        l.default_max_output_tokens_for_window(context_window)
    });
    if let Some(raw) = env_max_output_tokens
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match raw.parse::<u32>() {
            Ok(v) if v > 0 => max_output_tokens = v,
            _ => tracing::warn!(
                value = raw,
                "ignoring invalid OCTOS_MAX_OUTPUT_TOKENS; expected positive integer"
            ),
        }
    }
    (context_window, max_output_tokens)
}

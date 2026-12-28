use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Value, json};

use crate::{
    Block, Effort, Error, Event, Message, Protocol, Request, Role, StopReason, ToolCall, Usage,
};

/// Sentinel documented by Google for Gemini 3 tool-call history reconstructed
/// without a server-issued thought signature (e.g. after session resume or
/// cross-provider failover). Real signatures always take precedence.
const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

static GEMINI_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

fn model_leaf(model: &str) -> String {
    model
        .strip_prefix("models/")
        .unwrap_or(model)
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase()
}

fn is_openai_o_series(leaf: &str) -> bool {
    leaf.starts_with("o1") || leaf.starts_with("o3") || leaf.starts_with("o4")
}

fn openai_uses_completion_tokens(model: &str, official: bool) -> bool {
    if official {
        return true;
    }
    let leaf = model_leaf(model);
    is_openai_o_series(&leaf)
        || leaf.starts_with("gpt-5")
        || leaf.starts_with("gpt-6")
        || leaf.starts_with("gpt-4.1")
}

fn openai_fixed_temperature(model: &str) -> bool {
    let leaf = model_leaf(model);
    is_openai_o_series(&leaf)
        || leaf.starts_with("gpt-5")
        || leaf.starts_with("gpt-6")
        || leaf == "gpt-4.1-nano"
        || leaf.contains("kimi-k2")
        || leaf.contains("kimi-k3")
        || leaf.contains("minimax-m4")
        || leaf == "k3"
        || leaf.starts_with("k3-")
        || leaf.starts_with("k3.")
        || leaf.starts_with("kimi-for-coding")
}

fn is_kimi_thinking_model(leaf: &str) -> bool {
    leaf.contains("kimi-k2")
        || leaf.contains("kimi-k3")
        || leaf == "k3"
        || leaf.starts_with("k3-")
        || leaf.starts_with("k3.")
        || leaf.starts_with("kimi-for-coding")
}

fn parse_claude_version(model: &str) -> Option<(&'static str, u32, u32)> {
    let leaf = model_leaf(model);
    let rest = leaf.strip_prefix("claude-")?.split('@').next()?;
    let mut parts = rest.split(['-', '.']);
    let family = match parts.next()? {
        "fable" => return Some(("fable", 0, 0)),
        "mythos" => return Some(("mythos", 0, 0)),
        "opus" => "opus",
        "sonnet" => "sonnet",
        "haiku" => "haiku",
        _ => return None,
    };
    let version = |part: Option<&str>| {
        part.filter(|p| p.len() <= 2)
            .and_then(|p| p.parse::<u32>().ok())
    };
    let major = version(parts.next()).unwrap_or(0);
    let minor = version(parts.next()).unwrap_or(0);
    Some((family, major, minor))
}

fn anthropic_uses_adaptive_thinking(model: &str) -> bool {
    let leaf = model_leaf(model);
    if leaf.starts_with("minimax-m4") {
        return true;
    }
    match parse_claude_version(model) {
        Some(("fable" | "mythos", _, _)) => true,
        Some(("opus" | "sonnet", major, minor)) => (major, minor) >= (4, 6),
        _ => false,
    }
}

fn anthropic_accepts_sampling(model: &str, official: bool, thinking_enabled: bool) -> bool {
    let leaf = model_leaf(model);
    if leaf.starts_with("claude-") {
        if thinking_enabled {
            return false;
        }
        return match parse_claude_version(model) {
            Some(("fable" | "mythos", _, _)) => false,
            Some(("opus", major, minor)) if (major, minor) >= (4, 7) => false,
            Some(("sonnet" | "haiku", major, _)) if major >= 5 => false,
            _ => true,
        };
    }
    !official || !thinking_enabled
}

fn openai_effort(leaf: &str, effort: Effort, official: bool, responses: bool) -> &'static str {
    match effort {
        Effort::Off if official || responses || leaf.starts_with("deepseek-v4") => "none",
        Effort::Off => "off",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        // Older OpenAI reasoning models stop at high. GPT-5.2 introduced xhigh.
        Effort::Max if official => {
            let xhigh = leaf.starts_with("gpt-6")
                || leaf.starts_with("gpt-5.1-codex-max")
                || leaf
                    .strip_prefix("gpt-5.")
                    .and_then(|s| s.split('-').next()?.parse::<u32>().ok())
                    .is_some_and(|minor| minor >= 2);
            if xhigh { "xhigh" } else { "high" }
        }
        Effort::Max if responses || leaf.starts_with("qwen4") => "xhigh",
        Effort::Max => "max",
    }
}

#[cfg(test)]
pub(crate) fn request(protocol: Protocol, model: &str, input: &Request, official: bool) -> Value {
    request_on_route(protocol, Arc::from(model), input, official)
}

pub(crate) fn request_on_route(
    protocol: Protocol,
    route: Arc<str>,
    input: &Request,
    official: bool,
) -> Value {
    let model = &*route;
    let options = &input.options;
    let max = options.output_budget(model);
    match protocol {
        Protocol::OpenAi => {
            let leaf = model_leaf(model);
            let has_tools = !input.tools.is_empty();
            let mut messages = Vec::new();
            if !input.system.is_empty() {
                messages.push(json!({"role":"system","content":input.system}));
            }
            for message in &input.messages {
                openai_message(message, &leaf, official, has_tools, &mut messages);
            }
            let mut body = json!({"model":model,"stream":true,
                "stream_options":{"include_usage":true},"messages":messages});
            // Reasoning/new OpenAI families require max_completion_tokens even behind proxies;
            // local Chat Completions adapters for other models accept max_tokens.
            if let Some(max) = max {
                body[if openai_uses_completion_tokens(model, official) {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                }] = json!(max);
            }
            if !openai_fixed_temperature(model) {
                if let Some(temperature) = options.temperature {
                    body["temperature"] = json!(temperature);
                }
                if let Some(top_p) = options.top_p {
                    body["top_p"] = json!(top_p);
                }
                if !official && let Some(top_k) = options.top_k {
                    body["top_k"] = json!(top_k);
                }
            }
            if let Some(effort) = options.effort {
                body["reasoning_effort"] = json!(openai_effort(&leaf, effort, official, false));
            }
            if has_tools {
                body["tools"] =
                    json!(input.tools.iter().map(|t| json!({
                    "type":"function","function":{"name":t.name,"description":t.description,
                    "parameters":t.parameters}
                })).collect::<Vec<_>>());
            }
            body
        }
        Protocol::OpenAiResponses => openai_responses_request(&route, input, max, official),
        Protocol::Anthropic | Protocol::VertexAnthropic => {
            // Messages requires a positive max_tokens even for unknown models.
            let max = max.unwrap_or(8192);
            let mut messages: Vec<Value> = Vec::new();
            for m in &input.messages {
                let content: Vec<_> = m
                    .blocks
                    .iter()
                    .filter_map(|b| anthropic_block(b, official))
                    .collect();
                if content.is_empty() {
                    continue;
                }
                let msg_role = role(m.role);
                if let Some(last) = messages.last_mut()
                    && last["role"].as_str() == Some(msg_role)
                    && let Some(arr) = last["content"].as_array_mut()
                {
                    arr.extend(content);
                } else {
                    messages.push(json!({"role":msg_role,"content":content}));
                }
            }
            mark_last_anthropic_cache_breakpoint(&mut messages);
            let mut body =
                json!({"model":model,"stream":true,"max_tokens":max,"messages":messages});
            if !input.system.is_empty() {
                body["system"] = json!([{"type":"text","text":input.system,"cache_control":{"type":"ephemeral"}}]);
            }
            let thinking = options.effort.filter(|e| *e != Effort::Off);
            let is_qwen4 = model_leaf(model).starts_with("qwen4");
            let adaptive = anthropic_uses_adaptive_thinking(model);
            let mut thinking_enabled = false;
            if is_qwen4 && let Some(effort) = thinking {
                thinking_enabled = true;
                body["thinking"] = json!({"type":"adaptive"});
                body["output_config"] = json!({"effort":match effort {
                    Effort::Low => "low",
                    Effort::Medium | Effort::High => "high",
                    Effort::Max => "xhigh",
                    Effort::Off => unreachable!(),
                }});
            } else if adaptive {
                // Adaptive models (Claude Opus/Sonnet 4.6+, 5+, Fable/Mythos, MiniMax M4):
                // omit `thinking` when Off so Opus 5.5 (which rejects `disabled`) uses its default.
                if let Some(effort) = thinking {
                    thinking_enabled = true;
                    body["thinking"] = json!({"type":"adaptive"});
                    body["output_config"] = json!({"effort":match effort {
                        Effort::Low => "low", Effort::Medium => "medium",
                        Effort::High => "high", Effort::Max => "max", Effort::Off => unreachable!(),
                    }});
                }
            } else if let Some(effort) = thinking
                && max >= 1536
            {
                thinking_enabled = true;
                let (base, divisor) = match effort {
                    Effort::Low => (1024, 16),
                    Effort::Medium => (2048, 8),
                    Effort::High => (4096, 4),
                    Effort::Max => (8192, 2),
                    Effort::Off => unreachable!(),
                };
                // Keep Claude's fixed budgets. Compatible models scale with the output
                // window up to 4K / 8K / 16K / 32K, reserving room for the answer.
                let budget = if model_leaf(model).starts_with("claude-") {
                    base
                } else {
                    (max / divisor).clamp(base, base * 4)
                };
                body["thinking"] =
                    json!({"type":"enabled","budget_tokens":budget.min(max - (max / 4).max(512))});
            } else if options.effort.is_some() {
                body["thinking"] = json!({"type":"disabled"});
            }
            // Claude 4.7+/5+ and thinking-enabled Claude reject sampling overrides even via proxies.
            if anthropic_accepts_sampling(model, official, thinking_enabled) {
                if let Some(temperature) = options.temperature {
                    body["temperature"] = json!(temperature);
                }
                if let Some(top_p) = options.top_p {
                    body["top_p"] = json!(top_p);
                }
                if let Some(top_k) = options.top_k {
                    body["top_k"] = json!(top_k);
                }
            }
            if !input.tools.is_empty() {
                body["tools"] =
                    json!(input.tools.iter().map(|t| json!({
                    "name":t.name,"description":t.description,"input_schema":t.parameters
                })).collect::<Vec<_>>());
                body["tools"][input.tools.len() - 1]["cache_control"] = json!({"type":"ephemeral"});
            }
            if protocol == Protocol::VertexAnthropic
                && let Some(obj) = body.as_object_mut()
            {
                obj.remove("model");
                obj.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
            }
            body
        }
        Protocol::Gemini | Protocol::VertexGemini => {
            let leaf = model_leaf(model);
            let is_gemini_3 = leaf.starts_with("gemini-3");
            let current_turn_start = input.messages.iter().rposition(|m| {
                m.role == Role::User
                    && !m
                        .blocks
                        .iter()
                        .all(|b| matches!(b, Block::ToolResult { .. }))
            });
            let mut contents: Vec<Value> = Vec::new();
            for (idx, message) in input.messages.iter().enumerate() {
                let synthesize_sig =
                    is_gemini_3 && current_turn_start.is_some_and(|turn_start| idx > turn_start);
                if let Some((msg_role, parts)) = gemini_message_parts(message, synthesize_sig) {
                    push_or_merge_gemini(&mut contents, msg_role, parts);
                }
            }
            let mut generation = json!({});
            if let Some(max) = max {
                generation["maxOutputTokens"] = json!(max);
            }
            if let Some(temperature) = options.temperature {
                generation["temperature"] = json!(temperature);
            }
            if let Some(top_p) = options.top_p {
                generation["topP"] = json!(top_p);
            }
            if let Some(top_k) = options.top_k {
                generation["topK"] = json!(top_k);
            }
            if let Some(effort) = options.effort {
                let flash = leaf.contains("flash");
                generation["thinkingConfig"] = if is_gemini_3 {
                    json!({"includeThoughts":effort != Effort::Off, "thinkingLevel":match effort {
                        Effort::Off if flash => "minimal",
                        Effort::Off | Effort::Low => "low",
                        Effort::Medium if flash => "medium",
                        Effort::Medium | Effort::High | Effort::Max => "high",
                    }})
                } else {
                    json!({"includeThoughts":effort != Effort::Off, "thinkingBudget":match effort {
                        Effort::Off if leaf.contains("pro") => 128,
                        Effort::Off => 0,
                        Effort::Low => 1024, Effort::Medium => 2048,
                        Effort::High => 4096, Effort::Max => 8192,
                    }})
                };
            }
            let mut body = json!({"contents":contents,"generationConfig":generation});
            if !input.system.is_empty() {
                body["systemInstruction"] = json!({"parts":[{"text":input.system}]});
            }
            if !input.tools.is_empty() {
                let decls: Vec<Value> = if protocol == Protocol::VertexGemini {
                    input
                        .tools
                        .iter()
                        .map(|t| {
                            json!({
                                "name": t.name,
                                "description": t.description,
                                "parameters": sanitize_vertex_gemini_schema(&t.parameters),
                            })
                        })
                        .collect()
                } else {
                    input
                        .tools
                        .iter()
                        .map(|t| {
                            json!({
                                "name": t.name,
                                "description": t.description,
                                "parametersJsonSchema": t.parameters,
                            })
                        })
                        .collect()
                };
                body["tools"] = json!([{ "functionDeclarations": decls }]);
            }
            body
        }
        Protocol::Oasp => crate::oasp::build_submit_params(model, input),
    }
}

const MAX_SCHEMA_DEPTH: usize = 64;

/// Project a JSON Schema onto the OpenAPI 3.0 subset accepted by Vertex AI v1
/// `FunctionDeclaration.parameters`.
fn sanitize_vertex_gemini_schema(schema: &Value) -> Value {
    let mut out = schema.clone();
    sanitize_vertex_gemini_schema_in_place(&mut out, 0);
    out
}

fn sanitize_vertex_gemini_schema_in_place(value: &mut Value, depth: usize) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    let Some(obj) = value.as_object_mut() else {
        return;
    };

    if let Some(types) = obj.get("type").and_then(Value::as_array) {
        let mut saw_null = false;
        let mut non_null: Vec<String> = Vec::new();
        for item in types {
            if let Some(t) = item.as_str() {
                if t.eq_ignore_ascii_case("null") {
                    saw_null = true;
                } else {
                    non_null.push(t.to_owned());
                }
            }
        }
        if saw_null {
            obj.insert("nullable".into(), json!(true));
        }
        match non_null.len() {
            0 => {
                obj.remove("type");
            }
            1 => {
                obj.insert("type".into(), json!(non_null[0]));
            }
            _ => {
                obj.remove("type");
                if !obj.contains_key("anyOf") {
                    let branches: Vec<Value> =
                        non_null.into_iter().map(|t| json!({ "type": t })).collect();
                    obj.insert("anyOf".into(), Value::Array(branches));
                }
            }
        }
    }

    let mut any_of_null = false;
    let mut unwrap_sole_branch = None;
    let mut remove_any_of = false;
    if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
        branches.retain(|branch| {
            let is_null = branch.as_object().is_some_and(|b| {
                b.get("type").and_then(Value::as_str) == Some("null")
                    && b.keys().all(|k| k == "type")
            });
            if is_null {
                any_of_null = true;
            }
            !is_null
        });
        for branch in branches.iter_mut() {
            sanitize_vertex_gemini_schema_in_place(branch, depth + 1);
        }
        if any_of_null && branches.len() == 1 {
            if let Some(Value::Object(sole)) = branches.pop() {
                unwrap_sole_branch = Some(sole);
                remove_any_of = true;
            }
        } else if branches.is_empty() {
            remove_any_of = true;
        }
    }
    if any_of_null {
        obj.insert("nullable".into(), json!(true));
    }
    if remove_any_of {
        obj.remove("anyOf");
    }
    if let Some(sole) = unwrap_sole_branch {
        for (k, v) in sole {
            obj.entry(k).or_insert(v);
        }
    }

    // Property names belong to the tool, not to JSON Schema; preserve them verbatim
    // and sanitize each property's schema value.
    if let Some(properties) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for prop_schema in properties.values_mut() {
            sanitize_vertex_gemini_schema_in_place(prop_schema, depth + 1);
        }
    }
    if let Some(items) = obj.get_mut("items") {
        sanitize_vertex_gemini_schema_in_place(items, depth + 1);
    }

    if obj
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|values| values.iter().any(|v| !v.is_string()))
    {
        obj.remove("enum");
    }

    obj.retain(|key, _| {
        matches!(
            key.as_str(),
            "type"
                | "nullable"
                | "required"
                | "format"
                | "description"
                | "properties"
                | "items"
                | "enum"
                | "anyOf"
                | "minimum"
                | "maximum"
        )
    });
}

fn role(role: Role) -> &'static str {
    match role {
        Role::Assistant => "assistant",
        Role::User => "user",
    }
}

fn openai_message(
    message: &Message,
    model_leaf: &str,
    official: bool,
    has_tools: bool,
    out: &mut Vec<Value>,
) {
    let mut text = String::new();
    let mut images = Vec::new();
    let mut calls = Vec::new();
    let mut reasoning = String::new();
    for block in &message.blocks {
        match block {
            Block::Text { text: input } => text.push_str(input),
            Block::Reasoning { text, .. } => reasoning.push_str(text),
            Block::Image { media_type, data } => images.push(image_url(media_type, data)),
            Block::ToolCall(call) => calls.push(json!({"id":call.id,"type":"function",
                "function":{"name":call.name,"arguments":call.arguments.to_string()}})),
            Block::ToolResult { id, content, .. } => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push(json!({"role":"tool","tool_call_id":id,"content":text}));
                for block in content {
                    if let Block::Image { media_type, data } = block {
                        images.push(image_url(media_type, data));
                    }
                }
            }
            Block::RedactedReasoning { .. } | Block::ResponsesReasoning { .. } => {}
        }
    }
    if text.is_empty() && calls.is_empty() && images.is_empty() {
        return;
    }
    let content = if images.is_empty() {
        json!(text)
    } else {
        if !text.is_empty() {
            images.insert(0, json!({"type":"text","text":text}));
        }
        json!(images)
    };
    let mut value = json!({"role":role(message.role),"content":content});
    if !calls.is_empty() {
        value["tool_calls"] = json!(calls);
    }
    if message.role == Role::Assistant && !official {
        let is_deepseek = model_leaf.contains("deepseek");
        let is_kimi = is_kimi_thinking_model(model_leaf);
        if is_deepseek && has_tools {
            // DeepSeek thinking mode requires `reasoning_content` on every assistant row
            // of a tool-enabled request (empty string satisfies rows without thinking).
            value["reasoning_content"] = json!(reasoning);
        } else if is_kimi && (!calls.is_empty() || !reasoning.is_empty()) {
            value["reasoning_content"] = json!(if reasoning.is_empty() {
                "."
            } else {
                reasoning.as_str()
            });
        } else if !reasoning.is_empty() {
            value["reasoning_content"] = json!(reasoning);
        }
    }
    out.push(value);
}

fn image_url(media_type: &str, data: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{data}")}})
}

fn responses_function_call_id(call_id: &str) -> String {
    let sanitized: String = call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        return "fc_0".into();
    }
    if sanitized.starts_with("fc_") {
        if sanitized.len() <= 64 {
            return sanitized;
        }
        return format!("fc_{}", &sanitized[sanitized.len() - 61..]);
    }
    if sanitized.len() <= 61 {
        format!("fc_{sanitized}")
    } else {
        format!("fc_{}", &sanitized[sanitized.len() - 61..])
    }
}

fn push_or_merge_responses_user(items: &mut Vec<Value>, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = items.last_mut()
        && last["role"].as_str() == Some("user")
        && let Some(content) = last["content"].as_array_mut()
    {
        content.extend(parts);
        return;
    }
    items.push(json!({"role": "user", "content": parts}));
}

fn openai_responses_request(
    route: &Arc<str>,
    input: &Request,
    max: Option<u32>,
    official: bool,
) -> Value {
    let model = route.as_ref();
    let options = &input.options;
    let mut items = Vec::new();
    for message in &input.messages {
        match message.role {
            Role::User => {
                let mut tool_images = Vec::new();
                let mut user_parts = Vec::new();
                for block in &message.blocks {
                    match block {
                        Block::ToolResult { id, content, .. } => {
                            let text = content
                                .iter()
                                .filter_map(|b| match b {
                                    Block::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            items.push(json!({
                                "type": "function_call_output",
                                "call_id": id,
                                "output": text,
                            }));
                            for b in content {
                                if let Block::Image { media_type, data } = b {
                                    tool_images.push(json!({
                                        "type": "input_image",
                                        "image_url": format!("data:{media_type};base64,{data}"),
                                    }));
                                }
                            }
                        }
                        Block::Text { text } if !text.is_empty() => {
                            user_parts.push(json!({"type": "input_text", "text": text}));
                        }
                        Block::Image { media_type, data } => {
                            user_parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{media_type};base64,{data}"),
                            }));
                        }
                        _ => {}
                    }
                }
                if !tool_images.is_empty() {
                    tool_images.push(json!({
                        "type": "input_text",
                        "text": "(images returned by tool)",
                    }));
                    push_or_merge_responses_user(&mut items, tool_images);
                }
                push_or_merge_responses_user(&mut items, user_parts);
            }
            Role::Assistant => {
                let mut text_parts = Vec::new();
                let flush_text = |items: &mut Vec<Value>, parts: &mut Vec<Value>| {
                    if !parts.is_empty() {
                        items.push(json!({"role":"assistant", "content":std::mem::take(parts)}));
                    }
                };
                for block in &message.blocks {
                    match block {
                        Block::Text { text } if !text.is_empty() => {
                            text_parts.push(json!({"type": "output_text", "text": text}));
                        }
                        Block::ToolCall(call) => {
                            flush_text(&mut items, &mut text_parts);
                            items.push(json!({
                                "type": "function_call",
                                "id": responses_function_call_id(&call.id),
                                "call_id": call.id,
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            }));
                        }
                        Block::ResponsesReasoning {
                            route: Some(source),
                            id,
                            summary,
                            content,
                            encrypted_content,
                        } if Arc::ptr_eq(source, route) => {
                            flush_text(&mut items, &mut text_parts);
                            let mut item = json!({
                                "type": "reasoning",
                                "summary": summary.iter().map(|s| json!({"type":"summary_text","text":s})).collect::<Vec<_>>()
                            });
                            if let Some(id) = id {
                                item["id"] = json!(id);
                            }
                            if !content.is_empty() {
                                item["content"] = json!(
                                    content
                                        .iter()
                                        .map(|s| json!({"type":"reasoning_text","text":s}))
                                        .collect::<Vec<_>>()
                                );
                            }
                            if let Some(encrypted) = encrypted_content {
                                item["encrypted_content"] = json!(encrypted);
                            }
                            items.push(item);
                        }
                        _ => {}
                    }
                }
                flush_text(&mut items, &mut text_parts);
            }
        }
    }

    let mut body = json!({
        "model": model,
        "stream": true,
        "input": items,
    });
    if let Some(max) = max {
        body["max_output_tokens"] = json!(max);
    }
    if !input.system.is_empty() {
        body["instructions"] = json!(input.system);
    }
    if official {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if !official && !openai_fixed_temperature(model) {
        if let Some(temperature) = options.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(top_p) = options.top_p {
            body["top_p"] = json!(top_p);
        }
    }
    if let Some(effort) = options.effort {
        let effort_str = openai_effort(&model_leaf(model), effort, official, true);
        body["reasoning"] = json!({"effort": effort_str});
    }
    if !input.tools.is_empty() {
        body["tools"] = json!(
            input
                .tools
                .iter()
                .map(|t| json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                    "strict": false,
                }))
                .collect::<Vec<_>>()
        );
    }
    body
}

fn mark_last_anthropic_cache_breakpoint(messages: &mut [Value]) {
    let Some(content) = messages
        .last_mut()
        .and_then(|msg| msg.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for block in content.iter_mut().rev() {
        let Some(obj) = block.as_object_mut() else {
            continue;
        };
        if matches!(
            obj.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking")
        ) {
            continue;
        }
        obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
        break;
    }
}

fn anthropic_block(block: &Block, official: bool) -> Option<Value> {
    Some(match block {
        Block::Text { text } if !text.is_empty() => json!({"type":"text","text":text}),
        Block::Image { media_type, data } => json!({
            "type":"image","source":{"type":"base64","media_type":media_type,"data":data}
        }),
        Block::Reasoning { text, signature } => {
            let mut thinking = json!({"type":"thinking","thinking":text});
            if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                thinking["signature"] = json!(sig);
            } else if official {
                return None;
            }
            thinking
        }
        Block::RedactedReasoning { data } => json!({"type":"redacted_thinking","data":data}),
        Block::ToolCall(call) => {
            json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.arguments})
        }
        Block::ToolResult {
            id,
            content,
            is_error,
            ..
        } => json!({
            "type":"tool_result","tool_use_id":id,"is_error":is_error,
            "content":content.iter().filter_map(|b| anthropic_block(b, official)).collect::<Vec<_>>()
        }),
        _ => return None,
    })
}

fn gemini_message_parts(
    message: &Message,
    synthesize_missing_thought_signature: bool,
) -> Option<(&'static str, Vec<Value>)> {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut saw_tool_call = false;
    for block in &message.blocks {
        match block {
            Block::Text { text } => parts.push(json!({"text":text})),
            Block::Image { media_type, data } => {
                parts.push(json!({"inlineData":{"mimeType":media_type,"data":data}}));
            }
            Block::Reasoning {
                text,
                signature: Some(signature),
            } => {
                parts.push(json!({"text":text,"thought":true,"thoughtSignature":signature}));
            }
            Block::ToolCall(call) => {
                let is_first_call = !saw_tool_call;
                saw_tool_call = true;
                let mut part = json!({"functionCall":{"name":call.name,"args":call.arguments}});
                if !call.id.starts_with("gemini-") {
                    part["functionCall"]["id"] = json!(call.id);
                }
                if let Some(signature) = &call.signature {
                    part["thoughtSignature"] = json!(signature);
                } else if synthesize_missing_thought_signature && is_first_call {
                    part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE_VALIDATOR);
                }
                parts.push(part);
            }
            Block::ToolResult {
                id,
                name,
                content,
                is_error,
            } => {
                // Put all responses before image parts so parallel calls remain paired.
                let text: Vec<_> = content
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text { text } => Some(text.as_str()),
                        Block::Image { media_type, data } => {
                            images.push(json!({"inlineData":{"mimeType":media_type,"data":data}}));
                            None
                        }
                        _ => None,
                    })
                    .collect();
                let mut part = json!({"functionResponse":{"name":name,
                    "response":{(if *is_error { "error" } else { "output" }):text.join("\n")}}});
                if !id.starts_with("gemini-") {
                    part["functionResponse"]["id"] = json!(id);
                }
                parts.push(part);
            }
            _ => {}
        }
    }
    parts.extend(images);
    (!parts.is_empty()).then_some((
        if message.role == Role::Assistant {
            "model"
        } else {
            "user"
        },
        parts,
    ))
}

fn gemini_parts_compatible(existing: &[Value], incoming: &[Value]) -> bool {
    let existing_has_resp = existing.iter().any(|p| p.get("functionResponse").is_some());
    let incoming_has_resp = incoming.iter().any(|p| p.get("functionResponse").is_some());
    let existing_has_text = existing
        .iter()
        .any(|p| p.get("text").is_some() || p.get("inlineData").is_some());
    let incoming_has_text = incoming
        .iter()
        .any(|p| p.get("text").is_some() || p.get("inlineData").is_some());
    !((existing_has_resp && incoming_has_text) || (existing_has_text && incoming_has_resp))
}

fn push_or_merge_gemini(contents: &mut Vec<Value>, msg_role: &str, parts: Vec<Value>) {
    if let Some(last) = contents.last_mut()
        && last["role"].as_str() == Some(msg_role)
        && let Some(existing) = last["parts"].as_array_mut()
        && gemini_parts_compatible(existing, &parts)
    {
        existing.extend(parts);
        return;
    }
    contents.push(json!({"role": msg_role, "parts": parts}));
}

#[cfg(test)]
fn gemini_message(message: &Message) -> Option<Value> {
    gemini_message_parts(message, false)
        .map(|(msg_role, parts)| json!({"role": msg_role, "parts": parts}))
}

#[derive(Default)]
pub(crate) struct Decoder {
    protocol: Option<Protocol>,
    blocks: BTreeMap<usize, Block>,
    arguments: BTreeMap<usize, String>,
    item_ids: HashMap<String, usize>,
    started_blocks: std::collections::HashSet<usize>,
    stopped_blocks: std::collections::HashSet<usize>,
    route: Option<Arc<str>>,
    saw_refusal: bool,
    refusal_done: Option<String>,
    pub(crate) reason: Option<StopReason>,
    usage: Usage,
    progress_units: u64,
}

fn classify_stream_error(err: &Value) -> Error {
    if let Some(message) = err.as_str() {
        return Error::Protocol(message.to_owned());
    }
    let raw_message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("provider rejected stream");
    let kind = err["type"].as_str().unwrap_or_default();
    let status_str = err["status"].as_str().unwrap_or_default();
    let code_str = err["code"].as_str().unwrap_or_default();
    let code_num = err["code"].as_u64();
    let message = if !code_str.is_empty() && !raw_message.contains(code_str) {
        format!("{code_str}: {raw_message}")
    } else {
        raw_message.to_owned()
    };

    if kind == "overloaded_error" || matches!(code_str, "overloaded_error" | "overloaded") {
        return Error::Http {
            status: 529,
            message,
        };
    }
    if matches!(kind, "rate_limit_error" | "rate_limit_exceeded")
        || matches!(code_str, "rate_limit_exceeded" | "rate_limit_error")
        || status_str == "RESOURCE_EXHAUSTED"
        || code_num == Some(429)
    {
        return Error::Http {
            status: 429,
            message,
        };
    }
    if code_str == "insufficient_quota" || kind == "insufficient_quota" {
        return Error::Http {
            status: 402,
            message,
        };
    }
    if status_str == "UNAVAILABLE" || code_str == "service_unavailable" || code_num == Some(503) {
        return Error::Http {
            status: 503,
            message,
        };
    }
    if status_str == "DEADLINE_EXCEEDED" || code_str == "timeout" || code_num == Some(504) {
        return Error::Http {
            status: 504,
            message,
        };
    }
    if matches!(kind, "server_error" | "internal_error")
        || matches!(code_str, "server_error" | "internal_error")
        || status_str == "INTERNAL"
    {
        let status = code_num
            .and_then(|c| u16::try_from(c).ok())
            .filter(|c| (500..=599).contains(c))
            .unwrap_or(500);
        return Error::Http { status, message };
    }
    if kind == "api_error" {
        return Error::Interrupted(message);
    }
    if let Some(status) = code_num
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| (400..=599).contains(c))
    {
        return Error::Http { status, message };
    }
    Error::Protocol(message)
}

impl Decoder {
    pub(crate) fn for_route(route: Arc<str>) -> Self {
        Self {
            route: Some(route),
            ..Self::default()
        }
    }

    /// Monotonic counter incremented only when a decoded SSE frame carries real semantic
    /// progress (non-empty text/reasoning/tool-arg/signature delta, changed usage, or stop reason).
    pub(crate) fn progress_units(&self) -> u64 {
        self.progress_units
    }

    pub(crate) fn has_stop_reason(&self) -> bool {
        self.reason.is_some()
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, protocol: Protocol, value: &Value) -> Result<Vec<Event>, Error> {
        self.push_with_event(protocol, None, value)
    }

    pub(crate) fn push_with_event(
        &mut self,
        protocol: Protocol,
        sse_event: Option<&str>,
        value: &Value,
    ) -> Result<Vec<Event>, Error> {
        self.protocol = Some(protocol);
        if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
            return Err(classify_stream_error(err));
        }
        let mut events = Vec::new();
        match protocol {
            Protocol::OpenAi => self.openai(value, &mut events),
            Protocol::OpenAiResponses => self.openai_responses(value, sse_event, &mut events)?,
            Protocol::Anthropic | Protocol::VertexAnthropic => self.anthropic(value, &mut events),
            Protocol::Gemini | Protocol::VertexGemini => self.gemini(value, &mut events),
            Protocol::Oasp => return Err(Error::Protocol("use oasp::OaspDecoder for OASP".into())),
        }
        Ok(events)
    }

    pub(crate) fn finish(mut self) -> Result<Vec<Event>, Error> {
        let mut reason = self
            .reason
            .ok_or_else(|| Error::Interrupted("end of stream without a stop reason".into()))?;
        let mut events = Vec::new();
        for (index, block) in &mut self.blocks {
            if let Block::ToolCall(call) = block {
                if let Some(raw) = self.arguments.get(index).filter(|raw| !raw.is_empty()) {
                    match serde_json::from_str::<Value>(raw) {
                        Ok(value) if value.is_object() => call.arguments = value,
                        _ => call.invalid_arguments = true,
                    }
                } else if matches!(
                    self.protocol,
                    Some(Protocol::OpenAi | Protocol::OpenAiResponses)
                ) && reason == StopReason::MaxTokens
                {
                    // OpenAI always streams "{}" for valid zero-arg calls; empty raw args
                    // on length/incomplete means the call was truncated before arguments.
                    call.invalid_arguments = true;
                }
                call.invalid_arguments |= call.name.is_empty() || !call.arguments.is_object();
                if call.id.is_empty() {
                    call.id = format!("call_{index}");
                }
                events.push(Event::ToolCall(call.clone()));
            }
        }
        if reason == StopReason::EndTurn && !events.is_empty() {
            reason = StopReason::ToolUse;
        }
        events.push(Event::Done {
            reason,
            blocks: self.blocks.into_values().collect(),
        });
        Ok(events)
    }

    fn delta(&mut self, index: usize, text: &str, thought: bool, events: &mut Vec<Event>) {
        if text.is_empty() {
            return;
        }
        let block = self.blocks.entry(index).or_insert_with(|| {
            if thought {
                Block::Reasoning {
                    text: String::new(),
                    signature: None,
                }
            } else {
                Block::Text {
                    text: String::new(),
                }
            }
        });
        match block {
            Block::Reasoning { text: buffer, .. } | Block::Text { text: buffer } => {
                buffer.push_str(text)
            }
            _ => return,
        }
        self.progress_units += 1;
        events.push(if thought {
            Event::ReasoningDelta(text.into())
        } else {
            Event::TextDelta(text.into())
        });
    }

    fn openai(&mut self, v: &Value, events: &mut Vec<Event>) {
        if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
            let cache = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| usage["prompt_cache_hit_tokens"].as_u64())
                .unwrap_or_default();
            let prev = self.usage;
            self.usage = Usage {
                input_tokens: usage["prompt_tokens"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_sub(cache),
                output_tokens: number(usage, "completion_tokens"),
                cache_read_tokens: cache,
            };
            if self.usage != prev {
                self.progress_units += 1;
            }
            events.push(Event::Usage(self.usage));
        }
        let choice = &v["choices"][0];
        let delta = &choice["delta"];
        self.delta(
            0,
            delta["reasoning_content"]
                .as_str()
                .or_else(|| delta["reasoning"].as_str())
                .unwrap_or_default(),
            true,
            events,
        );
        self.delta(1, text(delta, "content"), false, events);
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (ordinal, part) in calls.iter().enumerate() {
                let index = 2 + part["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n < 4096)
                    .unwrap_or(ordinal);
                let block = self.blocks.entry(index).or_insert_with(|| {
                    Block::ToolCall(ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: json!({}),
                        signature: None,
                        invalid_arguments: false,
                    })
                });
                if let Block::ToolCall(call) = block {
                    let mut touched = false;
                    let id_part = text(part, "id");
                    if !id_part.is_empty() && call.id != id_part {
                        call.id = id_part.into();
                        touched = true;
                    }
                    let name_part = text(&part["function"], "name");
                    if !name_part.is_empty()
                        && (call.name.is_empty() || call.name != name_part || name_part.len() < 2)
                    {
                        call.name.push_str(name_part);
                        touched = true;
                    }
                    let args_part = text(&part["function"], "arguments");
                    if !args_part.is_empty() {
                        self.arguments.entry(index).or_default().push_str(args_part);
                        touched = true;
                    }
                    if touched {
                        self.progress_units += 1;
                    }
                }
            }
        }
        if let Some(stop) = choice["finish_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let next = stop_reason(stop);
            if self.reason != Some(next) {
                self.reason = Some(next);
                self.progress_units += 1;
            }
        }
    }

    fn responses_kind(block: &Block) -> &'static str {
        match block {
            Block::ToolCall(_) => "function_call",
            Block::ResponsesReasoning { .. } => "reasoning",
            Block::Text { .. } => "message",
            _ => unreachable!("unsupported Responses output item"),
        }
    }

    // Responses interleaves deltas for multiple items. Keep their output positions
    // even when one item has no deltas (e.g. an encrypted reasoning item).
    fn responses_slot(
        &mut self,
        kind: &str,
        id: &str,
        call_id: &str,
        index: Option<usize>,
        added: bool,
    ) -> usize {
        let compatible = |slot: &usize| {
            self.blocks
                .get(slot)
                .is_none_or(|b| Self::responses_kind(b) == kind)
        };
        let existing = self.item_ids.get(id).copied().filter(compatible);
        if call_id.is_empty()
            && let Some(slot) = existing
        {
            return slot;
        }
        let slot = existing
            .or_else(|| self.item_ids.get(call_id).copied().filter(compatible))
            .or_else(|| index.filter(compatible))
            .or_else(|| {
                if added || !id.is_empty() || !call_id.is_empty() {
                    return None;
                }
                self.blocks
                    .iter()
                    .rev()
                    .find_map(|(&i, b)| (Self::responses_kind(b) == kind).then_some(i))
            })
            .unwrap_or_else(|| {
                self.blocks
                    .last_key_value()
                    .map_or(0, |(i, _)| i.saturating_add(1))
            });
        for key in [id, call_id] {
            if !key.is_empty() {
                self.item_ids.insert(key.into(), slot);
            }
        }
        let block = self.blocks.entry(slot).or_insert_with(|| match kind {
            "function_call" => Block::ToolCall(ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: json!({}),
                signature: None,
                invalid_arguments: false,
            }),
            "reasoning" => Block::ResponsesReasoning {
                route: self.route.clone(),
                id: None,
                summary: Vec::new(),
                content: Vec::new(),
                encrypted_content: None,
            },
            _ => Block::Text {
                text: String::new(),
            },
        });
        // Some gateways supply the IDs only after output_item.added.
        match block {
            Block::ToolCall(call) if !call_id.is_empty() => call.id = call_id.into(),
            Block::ResponsesReasoning { id: item_id, .. } if !id.is_empty() => {
                *item_id = Some(id.into());
            }
            _ => {}
        }
        slot
    }

    fn responses_item(
        &mut self,
        item: &Value,
        index: Option<usize>,
        added: bool,
        events: &mut Vec<Event>,
    ) -> Option<usize> {
        let kind = text(item, "type");
        if !matches!(kind, "function_call" | "message" | "reasoning") {
            return None;
        }
        let item_id = text(item, "id");
        let call_id = text(item, "call_id");
        let prev_blocks_len = self.blocks.len();
        let slot = self.responses_slot(kind, item_id, call_id, index, added);
        let mut changed = self.blocks.len() > prev_blocks_len;
        match self.blocks.get_mut(&slot) {
            Some(Block::ToolCall(call)) if kind == "function_call" => {
                let name = text(item, "name");
                if !name.is_empty() && call.name != name {
                    call.name = name.to_owned();
                    changed = true;
                }
                if text(item, "status") == "incomplete" && !call.invalid_arguments {
                    call.invalid_arguments = true;
                    changed = true;
                }
                // A final item can complete a partial arguments delta.
                let args = text(item, "arguments");
                if !args.is_empty() && self.arguments.get(&slot).map(String::as_str) != Some(args) {
                    self.arguments.insert(slot, args.to_owned());
                    changed = true;
                }
            }
            Some(Block::ResponsesReasoning {
                summary,
                content,
                encrypted_content,
                ..
            }) if kind == "reasoning" => {
                if let Some(ciphertext) =
                    item["encrypted_content"].as_str().filter(|s| !s.is_empty())
                    && encrypted_content.as_deref() != Some(ciphertext)
                {
                    *encrypted_content = Some(ciphertext.to_owned());
                    changed = true;
                }
                for (name, parts) in [("summary", summary), ("content", content)] {
                    if let Some(values) = item[name].as_array() {
                        let final_parts: Vec<_> = values
                            .iter()
                            .filter_map(|part| part["text"].as_str().map(str::to_owned))
                            .collect();
                        if final_parts.iter().any(|p| !p.is_empty()) && *parts != final_parts {
                            *parts = final_parts;
                            changed = true;
                        }
                    }
                }
            }
            Some(Block::Text { text: buffer }) if kind == "message" => {
                if let Some(parts) = item["content"].as_array() {
                    let mut full = String::new();
                    for part in parts {
                        match text(part, "type") {
                            "refusal" => {
                                if !self.saw_refusal {
                                    self.saw_refusal = true;
                                    changed = true;
                                }
                            }
                            "output_text" => full.push_str(text(part, "text")),
                            _ => {}
                        }
                    }
                    if !full.is_empty() && *buffer != full {
                        if let Some(rest) =
                            full.strip_prefix(buffer.as_str()).filter(|s| !s.is_empty())
                        {
                            events.push(Event::TextDelta(rest.into()));
                        }
                        *buffer = full;
                        changed = true;
                    }
                }
            }
            _ => return None,
        }
        if changed {
            self.progress_units += 1;
        }
        Some(slot)
    }

    // A gateway can omit output_index on deltas and send an earlier item only
    // in the terminal array. Reorder by that array when it covers the stream.
    // Partial terminal arrays must not erase items already delivered by SSE.
    fn responses_output(&mut self, output: &[Value], events: &mut Vec<Event>) {
        let mut unnamed: BTreeMap<_, _> = self
            .blocks
            .iter()
            .map(|(&i, b)| (i, Self::responses_kind(b)))
            .collect();
        for slot in self.item_ids.values() {
            unnamed.remove(slot);
        }
        let mut order = HashMap::new();
        for (index, item) in output.iter().enumerate() {
            let kind = text(item, "type");
            let anonymous = text(item, "id").is_empty() && text(item, "call_id").is_empty();
            let position = if anonymous || unnamed.get(&index) == Some(&kind) {
                Some(index)
            } else {
                unnamed.iter().find_map(|(&i, &k)| (k == kind).then_some(i))
            };
            if let Some(slot) = self.responses_item(item, position, false, events) {
                unnamed.remove(&slot);
                order.insert(slot, index);
            }
        }
        if order.len() == self.blocks.len() && order.iter().any(|(i, j)| i != j) {
            for slot in self.item_ids.values_mut() {
                *slot = order[slot];
            }
            self.blocks = std::mem::take(&mut self.blocks)
                .into_iter()
                .map(|(slot, b)| (order[&slot], b))
                .collect();
            self.arguments = std::mem::take(&mut self.arguments)
                .into_iter()
                .map(|(slot, a)| (order[&slot], a))
                .collect();
        }
    }

    fn openai_responses(
        &mut self,
        v: &Value,
        sse_event: Option<&str>,
        events: &mut Vec<Event>,
    ) -> Result<(), Error> {
        let event_type = v
            .get("type")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .or(sse_event)
            .unwrap_or_default();
        let index = v["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok());
        let item_id = text(v, "item_id");
        match event_type {
            "response.output_text.delta" => {
                let delta = text(v, "delta");
                if !delta.is_empty() {
                    let slot = self.responses_slot("message", item_id, "", index, false);
                    self.delta(slot, delta, false, events);
                }
            }
            "response.reasoning.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.done"
            | "response.reasoning_summary_text.done" => {
                let slot = self.responses_slot("reasoning", item_id, "", index, false);
                if let Some(Block::ResponsesReasoning {
                    summary, content, ..
                }) = self.blocks.get_mut(&slot)
                {
                    let (parts, key) = if event_type.contains("summary") {
                        (summary, "summary_index")
                    } else {
                        (content, "content_index")
                    };
                    let part = number(v, key) as usize;
                    if part >= parts.len() {
                        parts.push(String::new());
                    }
                    let last = parts.len() - 1;
                    let buf = &mut parts[part.min(last)];
                    if event_type.ends_with(".done") {
                        if let Some(t) = v["text"].as_str() {
                            if !t.is_empty() && *buf != t {
                                self.progress_units += 1;
                            }
                            *buf = t.to_owned();
                        }
                    } else {
                        let t = v["delta"]
                            .as_str()
                            .unwrap_or_else(|| text(&v["delta"], "text"));
                        if !t.is_empty() {
                            buf.push_str(t);
                            self.progress_units += 1;
                            events.push(Event::ReasoningDelta(t.into()));
                        }
                    }
                }
            }
            "response.refusal.delta" => {
                if !text(v, "delta").is_empty() {
                    self.saw_refusal = true;
                    self.progress_units += 1;
                }
            }
            "response.refusal.done" => {
                let refusal_text = text(v, "refusal");
                if self.refusal_done.as_deref() != Some(refusal_text) {
                    self.refusal_done = Some(refusal_text.to_owned());
                    self.saw_refusal = true;
                    self.progress_units += 1;
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let added = event_type.ends_with(".added");
                // Unindexed deltas may get their first identifier in output_item.done.
                let index = index.or_else(|| {
                    let (&last, block) = self.blocks.last_key_value()?;
                    (!added
                        && Self::responses_kind(block) == text(&v["item"], "type")
                        && !self.item_ids.values().any(|&i| i == last))
                    .then_some(last)
                });
                self.responses_item(&v["item"], index, added, events);
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let slot =
                    self.responses_slot("function_call", item_id, text(v, "call_id"), index, false);
                if event_type.ends_with(".delta") {
                    let delta = text(v, "delta");
                    if !delta.is_empty() {
                        self.arguments.entry(slot).or_default().push_str(delta);
                        self.progress_units += 1;
                    }
                } else {
                    if let Some(Block::ToolCall(call)) = self.blocks.get_mut(&slot)
                        && let Some(name) = v["name"].as_str().filter(|s| !s.is_empty())
                        && call.name != name
                    {
                        call.name = name.to_owned();
                        self.progress_units += 1;
                    }
                    let args = text(v, "arguments");
                    if !args.is_empty()
                        && self.arguments.get(&slot).map(String::as_str) != Some(args)
                    {
                        self.arguments.insert(slot, args.to_owned());
                        self.progress_units += 1;
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = &v["response"];
                let status = text(response, "status");
                if status == "failed"
                    && let Some(err) = response.get("error").filter(|e| !e.is_null())
                {
                    return Err(classify_stream_error(err));
                }
                if let Some(output) = response["output"].as_array() {
                    self.responses_output(output, events);
                }
                if let Some(usage) = response.get("usage").filter(|u| u.is_object()) {
                    let cached = usage["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or_default();
                    self.usage = Usage {
                        input_tokens: number(usage, "input_tokens").saturating_sub(cached),
                        output_tokens: number(usage, "output_tokens"),
                        cache_read_tokens: cached,
                    };
                    events.push(Event::Usage(self.usage));
                }
                let incomplete = event_type == "response.incomplete" || status == "incomplete";
                let has_tool_calls = self
                    .blocks
                    .values()
                    .any(|b| matches!(b, Block::ToolCall(_)));
                let next = if incomplete {
                    if response["incomplete_details"]["reason"].as_str() == Some("content_filter") {
                        StopReason::Refused
                    } else {
                        StopReason::MaxTokens
                    }
                } else if self.saw_refusal {
                    StopReason::Refused
                } else if has_tool_calls {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                if self.reason != Some(next) {
                    self.reason = Some(next);
                    self.progress_units += 1;
                }
            }
            "response.failed" => {
                let response = &v["response"];
                let err = response
                    .get("error")
                    .filter(|e| !e.is_null())
                    .unwrap_or(response);
                return Err(classify_stream_error(err));
            }
            "error" => {
                let err = v.get("error").filter(|e| !e.is_null()).unwrap_or(v);
                return Err(classify_stream_error(err));
            }
            _ => {}
        }
        Ok(())
    }

    fn anthropic(&mut self, v: &Value, events: &mut Vec<Event>) {
        let index = number(v, "index") as usize;
        match text(v, "type") {
            "message_start" => self.anthropic_usage(&v["message"]["usage"], events),
            "message_delta" => {
                self.anthropic_usage(&v["usage"], events);
                if let Some(stop) = v["delta"]["stop_reason"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let next = stop_reason(stop);
                    if self.reason != Some(next) {
                        self.reason = Some(next);
                        self.progress_units += 1;
                    }
                }
            }
            "content_block_start" => {
                let b = &v["content_block"];
                let is_first = self.started_blocks.insert(index);
                match text(b, "type") {
                    "text" => {
                        if is_first {
                            self.progress_units += 1;
                        }
                        self.delta(index, text(b, "text"), false, events);
                    }
                    "thinking" => {
                        if is_first {
                            self.progress_units += 1;
                        }
                        self.blocks
                            .entry(index)
                            .or_insert_with(|| Block::Reasoning {
                                text: String::new(),
                                signature: b["signature"].as_str().map(str::to_owned),
                            });
                        self.delta(index, text(b, "thinking"), true, events);
                    }
                    "redacted_thinking" => {
                        if is_first {
                            self.progress_units += 1;
                        }
                        self.blocks
                            .entry(index)
                            .or_insert_with(|| Block::RedactedReasoning {
                                data: text(b, "data").into(),
                            });
                    }
                    "tool_use" => {
                        if is_first {
                            self.progress_units += 1;
                        }
                        self.blocks.entry(index).or_insert_with(|| {
                            Block::ToolCall(ToolCall {
                                id: text(b, "id").into(),
                                name: text(b, "name").into(),
                                arguments: b.get("input").cloned().unwrap_or_else(|| json!({})),
                                invalid_arguments: true,
                                signature: None,
                            })
                        });
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if self.stopped_blocks.insert(index) {
                    self.progress_units += 1;
                }
                if let Some(Block::ToolCall(call)) = self.blocks.get_mut(&index) {
                    call.invalid_arguments = false;
                }
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match text(d, "type") {
                    "text_delta" => self.delta(index, text(d, "text"), false, events),
                    "thinking_delta" => self.delta(index, text(d, "thinking"), true, events),
                    "input_json_delta" => {
                        let partial = text(d, "partial_json");
                        if !partial.is_empty() {
                            self.arguments.entry(index).or_default().push_str(partial);
                            self.progress_units += 1;
                        }
                    }
                    "signature_delta" => {
                        let sig = text(d, "signature");
                        if !sig.is_empty()
                            && let Some(Block::Reasoning { signature, .. }) =
                                self.blocks.get_mut(&index)
                        {
                            signature.get_or_insert_with(String::new).push_str(sig);
                            self.progress_units += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn anthropic_usage(&mut self, usage: &Value, events: &mut Vec<Event>) {
        if !usage.is_object() {
            return;
        }
        let prev = self.usage;
        if let Some(input) = usage["input_tokens"].as_u64()
            && (input > 0
                || self.usage.input_tokens == 0
                || usage.get("cache_creation_input_tokens").is_some())
        {
            self.usage.input_tokens =
                input.saturating_add(number(usage, "cache_creation_input_tokens"));
        }
        if let Some(cache) = usage["cache_read_input_tokens"].as_u64() {
            self.usage.cache_read_tokens = cache;
        }
        if let Some(output) = usage["output_tokens"].as_u64() {
            self.usage.output_tokens = output;
        }
        if self.usage != prev {
            self.progress_units += 1;
        }
        events.push(Event::Usage(self.usage));
    }

    fn gemini(&mut self, v: &Value, events: &mut Vec<Event>) {
        if let Some(usage) = v.get("usageMetadata") {
            let prev = self.usage;
            let cache = number(usage, "cachedContentTokenCount");
            self.usage = Usage {
                input_tokens: number(usage, "promptTokenCount").saturating_sub(cache),
                output_tokens: number(usage, "candidatesTokenCount")
                    .saturating_add(number(usage, "thoughtsTokenCount")),
                cache_read_tokens: cache,
            };
            if self.usage != prev {
                self.progress_units += 1;
            }
            events.push(Event::Usage(self.usage));
        }
        let candidate = &v["candidates"][0];
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                let new_index = self.blocks.len();
                if let Some(call) = part.get("functionCall") {
                    self.progress_units += 1;
                    self.blocks.insert(
                        new_index,
                        Block::ToolCall(ToolCall {
                            id: call["id"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    format!(
                                        "gemini-{}",
                                        GEMINI_CALL_SEQ.fetch_add(1, Ordering::Relaxed)
                                    )
                                }),
                            name: text(call, "name").into(),
                            arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
                            signature: part["thoughtSignature"].as_str().map(str::to_owned),
                            invalid_arguments: false,
                        }),
                    );
                } else {
                    let thought = part["thought"].as_bool().unwrap_or_default();
                    let signature = part["thoughtSignature"]
                        .as_str()
                        .filter(|sig| !sig.is_empty());
                    if let Some(delta) = part["text"].as_str() {
                        let index = match self.blocks.last_key_value() {
                            Some((&idx, Block::Text { .. })) if !thought => idx,
                            Some((
                                &idx,
                                Block::Reasoning {
                                    signature: None, ..
                                },
                            )) if thought => idx,
                            _ => new_index,
                        };
                        self.delta(index, delta, thought, events);
                        if thought && signature.is_some() && !self.blocks.contains_key(&index) {
                            self.blocks.insert(
                                index,
                                Block::Reasoning {
                                    text: String::new(),
                                    signature: None,
                                },
                            );
                        }
                        if let Some(sig) = signature
                            && self.attach_gemini_signature(index, sig)
                        {
                            self.progress_units += 1;
                        }
                    } else if let Some(sig) = signature
                        && self.attach_gemini_signature(new_index, sig)
                    {
                        self.progress_units += 1;
                    }
                }
            }
        }
        if let Some(stop) = candidate["finishReason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let next = stop_reason(stop);
            if self.reason != Some(next) {
                self.reason = Some(next);
                self.progress_units += 1;
            }
        } else if v["promptFeedback"]["blockReason"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            && self.reason != Some(StopReason::Refused)
        {
            self.reason = Some(StopReason::Refused);
            self.progress_units += 1;
        }
    }

    fn attach_gemini_signature(&mut self, preferred_index: usize, signature: &str) -> bool {
        if let Some(Block::Reasoning {
            signature: stored, ..
        }) = self.blocks.get_mut(&preferred_index)
        {
            if stored.as_deref() != Some(signature) {
                *stored = Some(signature.into());
                return true;
            }
            return false;
        }
        if let Some((
            _,
            Block::Reasoning {
                signature: stored, ..
            },
        )) = self.blocks.iter_mut().rev().find(|(_, b)| {
            matches!(
                b,
                Block::Reasoning {
                    signature: None,
                    ..
                }
            )
        }) {
            *stored = Some(signature.into());
            return true;
        }
        if let Some((
            _,
            Block::Reasoning {
                signature: Some(prev),
                ..
            },
        )) = self.blocks.last_key_value()
            && prev == signature
        {
            return false;
        }
        let next = self.blocks.len();
        self.blocks.insert(
            next,
            Block::Reasoning {
                text: String::new(),
                signature: Some(signature.into()),
            },
        );
        true
    }

    #[cfg(test)]
    pub(crate) fn block_count(&self) -> usize {
        self.blocks.len()
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or_default()
}

fn stop_reason(stop: &str) -> StopReason {
    match stop {
        "length" | "max_tokens" | "MAX_TOKENS" => StopReason::MaxTokens,
        "tool_calls" | "tool_use" => StopReason::ToolUse,
        "refusal" | "content_filter" | "SAFETY" | "RECITATION" | "BLOCKLIST"
        | "PROHIBITED_CONTENT" => StopReason::Refused,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay(blocks: Vec<Block>) -> Request {
        Request {
            system: String::new(),
            messages: vec![Message {
                role: Role::Assistant,
                blocks,
            }],
            tools: vec![],
            options: crate::Options::default(),
            context_id: None,
        }
    }

    fn decoded_blocks(decoder: Decoder) -> Vec<Block> {
        let Some(Event::Done { blocks, .. }) = decoder.finish().unwrap().pop() else {
            panic!("expected a terminal event");
        };
        blocks
    }

    #[test]
    fn responses_replays_gateway_items_in_output_order_with_final_arguments() {
        let route: Arc<str> = Arc::from("deepseek-v4.1-flash");
        let mut decoder = Decoder::for_route(route.clone());
        let first = json!({"type":"reasoning", "id":"rs_1", "summary":[],
            "content":[{"type":"reasoning_text","text":"inspect"}]});
        let last = json!({"type":"reasoning", "id":"rs_2",
            "summary":[{"type":"summary_text","text":"verified"}],
            "content":[{"type":"reasoning_text","text":"one"},{"type":"reasoning_text","text":"two"}]});
        let call = json!({"type":"function_call","id":"fc_call_1","call_id":"call_1",
            "name":"read_file","arguments":r#"{"path":"a.rs"}"#});
        for frame in [
            json!({"type":"response.output_item.added","output_index":1,
                "item":{"type":"function_call","id":"fc_call_1","call_id":"call_1",
                    "name":"read_file","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_call_1","delta":"{\"path\":"}),
            json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"rs_1","delta":"in"}),
            json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"rs_1","delta":"spect"}),
            json!({"type":"response.output_item.done","output_index":0,"item":first}),
            json!({"type":"response.output_item.done","output_index":2,"item":last}),
            json!({"type":"response.completed","response":{"output":[first,call,last]}}),
        ] {
            decoder.push(Protocol::OpenAiResponses, &frame).unwrap();
        }
        let blocks = decoded_blocks(decoder);
        assert!(
            matches!(&blocks[1], Block::ToolCall(c) if !c.invalid_arguments && c.arguments["path"] == "a.rs")
        );
        let req = replay(blocks);
        let body = request_on_route(Protocol::OpenAiResponses, route, &req, false);
        assert_eq!(body["input"], json!([first, call, last]));
        assert!(body.get("include").is_none());
    }

    #[test]
    fn responses_terminal_reasoning_before_a_streamed_call_without_output_index() {
        let route: Arc<str> = Arc::from("gateway");
        let mut decoder = Decoder::for_route(route.clone());
        let reasoning =
            json!({"type":"reasoning","id":"rs","summary":[],"encrypted_content":"opaque"});
        let call = json!({"type":"function_call","name":"test","id":"fc_one","call_id":"one","arguments":"{\"n\":1}"});
        for frame in [
            json!({"type":"response.output_item.done","item":call}),
            json!({"type":"response.completed","response":{"output":[reasoning,call]}}),
        ] {
            decoder.push(Protocol::OpenAiResponses, &frame).unwrap();
        }
        let req = replay(decoded_blocks(decoder));
        let body = request_on_route(Protocol::OpenAiResponses, route, &req, false);
        assert_eq!(body["input"], json!([reasoning, call]));
    }

    #[test]
    fn responses_terminal_ids_reconcile_anonymous_text_without_repeating_it() {
        let message =
            json!({"type":"message","id":"msg","content":[{"type":"output_text","text":"answer"}]});
        for has_item_done in [false, true] {
            let mut decoder = Decoder::default();
            let streamed = decoder
                .push(
                    Protocol::OpenAiResponses,
                    &json!({
                        "type":"response.output_text.delta","delta":"answer"
                    }),
                )
                .unwrap();
            assert!(matches!(streamed.as_slice(), [Event::TextDelta(t)] if t == "answer"));
            if has_item_done {
                let done = decoder
                    .push(
                        Protocol::OpenAiResponses,
                        &json!({
                            "type":"response.output_item.done","item":message
                        }),
                    )
                    .unwrap();
                assert!(done.is_empty());
            }
            let terminal = decoder.push(Protocol::OpenAiResponses, &json!({
                "type":"response.completed","response":{"output":[
                    {"type":"reasoning","id":"rs","summary":[],"encrypted_content":"opaque"}, message
                ]}
            })).unwrap();
            assert!(terminal.is_empty());
            assert!(matches!(decoded_blocks(decoder).as_slice(), [
                Block::ResponsesReasoning { id: Some(id), .. }, Block::Text { text }
            ] if id == "rs" && text == "answer"));
        }
    }

    #[test]
    fn responses_replays_encrypted_item_only_on_original_route_and_never_after_restore() {
        let route: Arc<str> = Arc::from("gpt-5.2");
        let item = json!({"type":"reasoning","id":"rs_private","encrypted_content":"ciphertext",
            "summary":[{"type":"summary_text","text":"only on this route"}]});
        let mut decoder = Decoder::for_route(route.clone());
        decoder
            .push(
                Protocol::OpenAiResponses,
                &json!({
                    "type":"response.completed","response":{"output":[item,
                        {"type":"message","content":[{"type":"output_text","text":"ok"}]}]}
                }),
            )
            .unwrap();
        let mut req = replay(decoded_blocks(decoder));
        let same = request_on_route(Protocol::OpenAiResponses, route.clone(), &req, true);
        assert_eq!(same["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(same["input"][0], item);
        for protocol in [
            Protocol::OpenAiResponses,
            Protocol::OpenAi,
            Protocol::Anthropic,
            Protocol::Gemini,
        ] {
            // A different backend can serve exactly the same model.
            let other = request_on_route(protocol, Arc::from(&*route), &req, false).to_string();
            assert!(other.contains("ok"));
            for secret in ["rs_private", "ciphertext", "only on this route"] {
                assert!(!other.contains(secret), "{protocol:?}");
            }
        }
        let saved = serde_json::to_value(&req.messages).unwrap();
        assert!(saved[0]["blocks"][0].get("route").is_none());
        req.messages = serde_json::from_value(saved).unwrap();
        let restored = request_on_route(Protocol::OpenAiResponses, route, &req, true);
        assert_eq!(restored["input"], json!([same["input"][1]]));
    }

    #[test]
    fn responses_delta_only_reasoning_and_arguments_done_stay_separate() {
        let route: Arc<str> = Arc::from("gateway");
        let mut decoder = Decoder::for_route(route.clone());
        for frame in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning"}}),
            json!({"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs","delta":"brief"}),
            json!({"type":"response.reasoning_text.delta","item_id":"rs","delta":"first"}),
            json!({"type":"response.reasoning_text.delta","item_id":"rs","content_index":1,"delta":"second"}),
            json!({"type":"response.output_text.delta","item_id":"keepalive","delta":""}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc","delta":"{\"a\""}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc","call_id":"tool_1","name":"test","arguments":"{\"a\":1}"}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ] {
            decoder.push(Protocol::OpenAiResponses, &frame).unwrap();
        }
        let blocks = decoded_blocks(decoder);
        assert!(matches!(
            blocks.as_slice(),
            [Block::ResponsesReasoning { .. }, Block::ToolCall(_)]
        ));
        let req = replay(blocks);
        let body = request_on_route(Protocol::OpenAiResponses, route, &req, false);
        assert_eq!(
            body["input"][0],
            json!({"type":"reasoning","id":"rs",
            "summary":[{"type":"summary_text","text":"brief"}],
            "content":[{"type":"reasoning_text","text":"first"},{"type":"reasoning_text","text":"second"}]})
        );
        assert_eq!(body["input"][1]["arguments"], r#"{"a":1}"#);
        assert_eq!(body["input"][1]["call_id"], "tool_1");
    }

    #[test]
    fn anthropic_start_signature_and_unsigned_compatible_thinking() {
        let mut decoder = Decoder::default();
        for frame in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"a","signature":"abc"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"def"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"b","signature":""}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":"c"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        ] {
            decoder.push(Protocol::Anthropic, &frame).unwrap();
        }
        let req = replay(decoded_blocks(decoder));
        let signed = json!({"type":"thinking","thinking":"a","signature":"abcdef"});
        let official = request(Protocol::Anthropic, "claude", &req, true);
        assert_eq!(official["messages"][0]["content"], json!([signed]));
        for model in ["deepseek-v4.1-flash", "qwen4-35b"] {
            let gateway = request(Protocol::Anthropic, model, &req, false);
            assert_eq!(
                gateway["messages"][0]["content"],
                json!([signed,
                {"type":"thinking","thinking":"b"}, {"type":"thinking","thinking":"c"}])
            );
        }
    }

    #[test]
    fn anthropic_scales_compatible_thinking_and_caches_last_tool() {
        let mut req = replay(vec![]);
        req.tools = ["read", "write"]
            .map(|name| crate::ToolSpec {
                name: name.into(),
                description: String::new(),
                parameters: json!({"type":"object"}),
            })
            .into();
        for (effort, budget) in [
            (Effort::Low, 4096),
            (Effort::Medium, 8192),
            (Effort::High, 16384),
            (Effort::Max, 32768),
        ] {
            req.options.effort = Some(effort);
            req.options.max_output_tokens = 131072;
            let body = request(Protocol::Anthropic, "deepseek-v4.1-flash", &req, false);
            assert_eq!(body["thinking"]["budget_tokens"], budget);
            assert!(body["tools"][0].get("cache_control").is_none());
            assert_eq!(
                body["tools"][1]["cache_control"],
                json!({"type":"ephemeral"})
            );
        }
        let claude = request(Protocol::Anthropic, "claude-sonnet-4-5", &req, false);
        assert_eq!(claude["thinking"]["budget_tokens"], 8192);
        req.options.max_output_tokens = 1536;
        assert_eq!(
            request(Protocol::Anthropic, "compatible", &req, false)["thinking"]["budget_tokens"],
            1024
        );
        req.options.max_output_tokens = 1535;
        assert_eq!(
            request(Protocol::Anthropic, "compatible", &req, false)["thinking"]["type"],
            "disabled"
        );
    }

    #[test]
    fn max_effort_matches_chat_and_responses_model_capabilities() {
        let mut req = replay(vec![]);
        req.options.effort = Some(serde_json::from_str(r#""xhigh""#).unwrap());
        for (model, official, chat, responses) in [
            ("gpt-5", true, "high", "high"),
            ("gpt-5.2", true, "xhigh", "xhigh"),
            ("deepseek-v4.1-flash", false, "max", "xhigh"),
            ("Qwen4-35B", false, "xhigh", "xhigh"),
        ] {
            assert_eq!(
                request(Protocol::OpenAi, model, &req, official)["reasoning_effort"],
                chat
            );
            assert_eq!(
                request(Protocol::OpenAiResponses, model, &req, official)["reasoning"]["effort"],
                responses
            );
        }
    }

    #[test]
    fn deepseek_v4_maps_effort_off_to_none_and_keeps_low_high() {
        for (effort, expected) in [
            (Effort::Off, "none"),
            (Effort::Low, "low"),
            (Effort::High, "high"),
        ] {
            let req = Request {
                system: "sys".into(),
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
                options: crate::Options {
                    effort: Some(effort),
                    ..Default::default()
                },
                context_id: None,
            };
            let body = request(Protocol::OpenAi, "deepseek-v4.1-flash", &req, false);
            assert_eq!(body["reasoning_effort"], expected);
        }
    }

    #[test]
    fn output_budget_tracks_model_and_preserves_large_explicit_requests() {
        let mut input = Request {
            system: String::new(),
            messages: vec![],
            tools: vec![],
            options: Default::default(),
            context_id: None,
        };
        for (protocol, field) in [
            (Protocol::OpenAi, "/max_tokens"),
            (Protocol::OpenAiResponses, "/max_output_tokens"),
            (Protocol::Gemini, "/generationConfig/maxOutputTokens"),
            (Protocol::VertexGemini, "/generationConfig/maxOutputTokens"),
            (Protocol::Anthropic, "/max_tokens"),
            (Protocol::VertexAnthropic, "/max_tokens"),
        ] {
            input.options.max_output_tokens = 0;
            let known = request(protocol, "gaac/deepseek-v4.1-flash", &input, false);
            assert_eq!(known.pointer(field), Some(&json!(262144)));
            let unknown = request(protocol, "custom-unknown", &input, false);
            if matches!(protocol, Protocol::Anthropic | Protocol::VertexAnthropic) {
                assert!(unknown.pointer(field).unwrap().as_u64().unwrap() > 0);
            } else {
                assert!(unknown.pointer(field).is_none());
            }
            input.options.max_output_tokens = 131072;
            let explicit = request(protocol, "custom-unknown", &input, false);
            assert_eq!(explicit.pointer(field), Some(&json!(131072)));
        }
        assert_eq!(
            request(Protocol::OpenAi, "gpt-5", &input, true)["max_completion_tokens"],
            131072
        );
    }

    #[test]
    fn compatible_requests_keep_sampling_and_effort() {
        let mut input = Request {
            system: "system".into(),
            messages: vec![Message::text(Role::User, "task")],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 4096,
                temperature: Some(0.37),
                top_p: Some(0.8),
                top_k: Some(24),
                effort: Some(Effort::Off),
                ..crate::Options::default()
            },
            context_id: None,
        };
        for (effort, wire) in [
            (Effort::Off, "off"),
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Max, "xhigh"),
        ] {
            input.options.effort = Some(effort);
            let body = request(Protocol::OpenAi, "Qwen4-35B-A3B", &input, false);
            assert_eq!(body["reasoning_effort"], wire);
            assert_eq!(body["temperature"], 0.37);
            let body = request(
                Protocol::Anthropic,
                "custom-compatible-model",
                &input,
                false,
            );
            assert_eq!(body["temperature"], 0.37);
            assert_eq!(body["top_p"], 0.8);
            assert_eq!(body["top_k"], 24);
            if effort == Effort::Off {
                assert_eq!(body["thinking"]["type"], "disabled");
            } else {
                assert!(
                    (1024..=3072).contains(&body["thinking"]["budget_tokens"].as_u64().unwrap())
                );
            }
        }
    }

    #[test]
    fn anthropic_qwen4_encodes_adaptive_thinking_and_output_config_effort() {
        let mut input = Request {
            system: "system".into(),
            messages: vec![Message::text(Role::User, "task")],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 4096,
                temperature: Some(0.37),
                top_p: Some(0.8),
                top_k: Some(24),
                effort: None,
                ..crate::Options::default()
            },
            context_id: None,
        };
        for (effort, expected_effort) in [
            (Effort::Off, None),
            (Effort::Low, Some("low")),
            (Effort::Medium, Some("high")),
            (Effort::High, Some("high")),
            (Effort::Max, Some("xhigh")),
        ] {
            input.options.effort = Some(effort);
            let body = request(Protocol::Anthropic, "qwen4-35b-a3b", &input, false);
            assert_eq!(body["temperature"], 0.37);
            assert_eq!(body["top_p"], 0.8);
            assert_eq!(body["top_k"], 24);
            match expected_effort {
                None => {
                    assert_eq!(body["thinking"], json!({"type": "disabled"}));
                    assert!(body.get("output_config").is_none());
                }
                Some(level) => {
                    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
                    assert_eq!(body["output_config"], json!({"effort": level}));
                }
            }
        }
    }

    #[test]
    fn anthropic_max_tokens_finalizes_and_does_not_validate_a_partial_tool_call() {
        let mut decoder = Decoder::default();
        for frame in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":19,"cache_read_input_tokens":70}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"notes"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool1","name":"write_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":1024}}),
        ] {
            decoder.push(Protocol::Anthropic, &frame).unwrap();
        }
        assert_eq!(
            decoder.usage,
            Usage {
                input_tokens: 19,
                cache_read_tokens: 70,
                output_tokens: 1024
            }
        );
        let done = decoder.finish().unwrap();
        assert!(matches!(&done[0], Event::ToolCall(tool) if tool.invalid_arguments));
        assert!(
            matches!(&done[1], Event::Done { reason: StopReason::MaxTokens, blocks } if
            !blocks.iter().any(|b| matches!(b, Block::Text { .. })))
        );
    }

    #[test]
    fn openai_fragments_and_gemini_tool_signatures_survive_streaming() {
        let mut decoder = Decoder::default();
        for frame in [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"abc","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":8,"prompt_tokens_details":{"cached_tokens":9}}}),
        ] {
            decoder.push(Protocol::OpenAi, &frame).unwrap();
        }
        assert_eq!(decoder.usage.cache_read_tokens, 9);
        assert_eq!(decoder.usage.input_tokens, 3);
        assert!(
            matches!(&decoder.finish().unwrap()[0], Event::ToolCall(tool) if !tool.invalid_arguments && tool.arguments["path"] == "a")
        );
        let mut decoder = Decoder::default();
        decoder
            .push(
                Protocol::Gemini,
                &json!({"candidates":[{"content":{"parts":[
            {"functionCall":{"name":"read_file","args":{"path":"a"}},"thoughtSignature":"signature"}
        ]},"finishReason":"STOP"}]}),
            )
            .unwrap();
        let done = decoder.finish().unwrap();
        let Event::Done {
            reason: StopReason::ToolUse,
            blocks,
        } = &done[1]
        else {
            panic!("missing tool completion");
        };
        let message = Message {
            role: Role::Assistant,
            blocks: blocks.clone(),
        };
        assert_eq!(
            gemini_message(&message).unwrap()["parts"][0]["thoughtSignature"],
            "signature"
        );
    }

    #[test]
    fn anthropic_request_marks_system_and_last_message_cache_breakpoints() {
        let req = Request {
            system: "sys prompt".into(),
            messages: vec![
                Message::text(Role::User, "first turn"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Text {
                            text: "reply".into(),
                        },
                        Block::Reasoning {
                            text: "thought".into(),
                            signature: Some("sig".into()),
                        },
                    ],
                },
            ],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 1024,
                ..crate::Options::default()
            },
            context_id: None,
        };
        let body = request(Protocol::Anthropic, "claude-sonnet-4-6", &req, true);
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            body["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        // Thinking block at index 1 is skipped; text block at index 0 receives the breakpoint.
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            body["messages"][1]["content"][1]
                .get("cache_control")
                .is_none()
        );
    }

    #[test]
    fn openai_request_respects_reasoning_model_quirks_and_reasoning_content() {
        let req = Request {
            system: "sys".into(),
            messages: vec![
                Message::text(Role::User, "hi"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Reasoning {
                            text: "step 1".into(),
                            signature: None,
                        },
                        Block::Text {
                            text: "answer".into(),
                        },
                    ],
                },
                Message::text(Role::User, "next"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![Block::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "a.rs"}),
                        signature: None,
                        invalid_arguments: false,
                    })],
                },
            ],
            tools: vec![crate::ToolSpec {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            }],
            options: crate::Options {
                max_output_tokens: 2048,
                temperature: Some(0.5),
                top_p: Some(0.9),
                top_k: Some(40),
                effort: Some(Effort::Medium),
                ..crate::Options::default()
            },
            context_id: None,
        };

        // Proxied gpt-5 / o3 still uses max_completion_tokens and omits temperature/top_p/top_k.
        for model in ["o3-mini", "gpt-5.2", "gpt-6", "openai/o4-mini"] {
            let body = request(Protocol::OpenAi, model, &req, false);
            assert_eq!(body["max_completion_tokens"], 2048, "model={model}");
            assert!(body.get("max_tokens").is_none(), "model={model}");
            assert!(body.get("temperature").is_none(), "model={model}");
            assert!(body.get("top_p").is_none(), "model={model}");
            assert!(body.get("top_k").is_none(), "model={model}");
        }

        // DeepSeek with tools emits reasoning_content on EVERY assistant message ("" when absent).
        let ds = request(Protocol::OpenAi, "deepseek-reasoner", &req, false);
        assert_eq!(ds["messages"][2]["reasoning_content"], "step 1");
        assert_eq!(ds["messages"][4]["reasoning_content"], "");

        // Kimi K2/K3 omits sampling params and provides "." stub on reasoning-less tool call.
        let kimi = request(Protocol::OpenAi, "kimi-k2.5", &req, false);
        assert!(kimi.get("temperature").is_none());
        assert!(kimi.get("top_p").is_none());
        assert_eq!(kimi["messages"][2]["reasoning_content"], "step 1");
        assert_eq!(kimi["messages"][4]["reasoning_content"], ".");

        // Official OpenAI does not emit non-standard reasoning_content.
        let official = request(Protocol::OpenAi, "gpt-5", &req, true);
        assert!(official["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn openai_decoder_marks_empty_length_truncated_tool_call_invalid_and_dedups_repeated_name() {
        let mut decoder = Decoder::default();
        for frame in [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"write_file","arguments":""}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"write_file","arguments":""}}]},"finish_reason":"length"}]}),
        ] {
            decoder.push(Protocol::OpenAi, &frame).unwrap();
        }
        let done = decoder.finish().unwrap();
        assert!(matches!(
            &done[0],
            Event::ToolCall(tool) if tool.name == "write_file" && tool.invalid_arguments
        ));
        assert!(matches!(
            &done[1],
            Event::Done {
                reason: StopReason::MaxTokens,
                ..
            }
        ));
    }

    #[test]
    fn anthropic_adaptive_sampling_and_same_role_merge() {
        let req = Request {
            system: "sys".into(),
            messages: vec![
                Message::text(Role::User, "first"),
                // Unsigned reasoning-only assistant message gets dropped on official Anthropic
                Message {
                    role: Role::Assistant,
                    blocks: vec![Block::Reasoning {
                        text: "unsigned".into(),
                        signature: None,
                    }],
                },
                Message::text(Role::User, "second"),
            ],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 4096,
                temperature: Some(0.4),
                top_p: Some(0.9),
                top_k: Some(10),
                effort: Some(Effort::High),
                ..crate::Options::default()
            },
            context_id: None,
        };

        // Proxied Claude Opus 5.5 / 4.7 / 4.6 (hyphen & dot notation) / Fable / Mythos use adaptive thinking and omit sampling.
        for model in [
            "anthropic/claude-opus-4-7",
            "anthropic/claude-opus-4.7",
            "anthropic/claude-opus-4.6",
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-fable",
            "claude-mythos",
        ] {
            let body = request(Protocol::Anthropic, model, &req, false);
            assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{model}");
            assert_eq!(body["output_config"], json!({"effort": "high"}), "{model}");
            assert!(body.get("temperature").is_none(), "{model}");
            assert!(body.get("top_p").is_none(), "{model}");
            assert!(body.get("top_k").is_none(), "{model}");
            assert_eq!(
                body["messages"][1]["content"][0],
                json!({"type":"thinking","thinking":"unsigned"})
            );
            // Adjacent user messages after dropping unsigned reasoning must be merged.
            let body = request(Protocol::Anthropic, model, &req, true);
            assert_eq!(body["messages"].as_array().unwrap().len(), 1);
            assert_eq!(body["messages"][0]["content"].as_array().unwrap().len(), 2);
        }

        // Effort::Off on adaptive Claude Opus 5.5 omits `thinking` instead of sending `disabled`.
        let mut off_req = req.clone();
        off_req.options.effort = Some(Effort::Off);
        let body = request(Protocol::Anthropic, "claude-opus-5-5", &off_req, true);
        assert!(body.get("thinking").is_none());
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn gemini_3_sentinel_models_prefix_unique_ids_and_signature_capture() {
        let req = Request {
            system: "sys".into(),
            messages: vec![
                Message::text(Role::User, "u1"),
                Message::text(Role::User, "u2"),
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::ToolCall(ToolCall {
                            id: "call_1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "a"}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "call_2".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "b"}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                    ],
                },
            ],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 4096,
                effort: Some(Effort::Medium),
                ..crate::Options::default()
            },
            context_id: None,
        };

        let body = request(
            Protocol::Gemini,
            "models/gemini-3-flash-preview",
            &req,
            true,
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "medium"
        );
        // Adjacent user messages merged into one user content.
        assert_eq!(body["contents"].as_array().unwrap().len(), 2);
        assert_eq!(body["contents"][0]["parts"].as_array().unwrap().len(), 2);
        // First functionCall gets sentinel; parallel sibling stays unsigned.
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            SKIP_THOUGHT_SIGNATURE_VALIDATOR
        );
        assert!(
            body["contents"][1]["parts"][1]
                .get("thoughtSignature")
                .is_none()
        );

        // Thought signature on empty thought part or non-thought part is preserved, and IDs are unique.
        let mut d1 = Decoder::default();
        d1.push(
            Protocol::Gemini,
            &json!({"candidates":[{"content":{"parts":[
                {"text":"thinking","thought":true},
                {"text":"","thought":true,"thoughtSignature":"sig-empty"},
                {"functionCall":{"name":"read_file","args":{}}}
            ]},"finishReason":"STOP"}]}),
        )
        .unwrap();
        let ev1 = d1.finish().unwrap();

        let mut d2 = Decoder::default();
        d2.push(
            Protocol::Gemini,
            &json!({"candidates":[{"content":{"parts":[
                {"text":"answer","thoughtSignature":"sig-on-text"},
                {"functionCall":{"name":"read_file","args":{}}}
            ]},"finishReason":"STOP"}]}),
        )
        .unwrap();
        let ev2 = d2.finish().unwrap();

        let id1 = match &ev1[0] {
            Event::ToolCall(c) => c.id.clone(),
            _ => panic!("expected tool call"),
        };
        let id2 = match &ev2[0] {
            Event::ToolCall(c) => c.id.clone(),
            _ => panic!("expected tool call"),
        };
        assert_ne!(
            id1, id2,
            "Gemini fallback tool-call IDs must be unique across turns"
        );
        let Event::Done { blocks: b1, .. } = &ev1[1] else {
            panic!()
        };
        assert!(b1.iter().any(|b| matches!(
            b,
            Block::Reasoning { signature: Some(s), .. } if s == "sig-empty"
        )));
        let Event::Done { blocks: b2, .. } = &ev2[1] else {
            panic!()
        };
        assert!(b2.iter().any(|b| matches!(
            b,
            Block::Reasoning { signature: Some(s), .. } if s == "sig-on-text"
        )));
    }

    #[test]
    fn midstream_sse_errors_classify_gemini_and_openai_as_retryable_http() {
        let mut dec = Decoder::default();
        let err = dec
            .push(
                Protocol::Gemini,
                &json!({"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Http { status: 429, .. }));
        assert!(err.is_retryable());

        let err = dec
            .push(
                Protocol::Gemini,
                &json!({"error":{"code":503,"message":"overloaded","status":"UNAVAILABLE"}}),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Http { status: 503, .. }));
        assert!(err.is_retryable());

        let err = dec
            .push(
                Protocol::OpenAi,
                &json!({"error":{"type":"server_error","message":"internal"}}),
            )
            .unwrap_err();
        assert!(matches!(err, Error::Http { status: 500, .. }));
        assert!(err.is_retryable());
    }

    #[test]
    fn openai_responses_request_encodes_instructions_tools_effort_sampling_fc_ids_and_tool_images()
    {
        let mut req = Request {
            system: "You are helpful.".into(),
            messages: vec![
                Message {
                    role: Role::User,
                    blocks: vec![
                        Block::Text {
                            text: "Inspect this".into(),
                        },
                        Block::Image {
                            media_type: "image/png".into(),
                            data: "AAAA".into(),
                        },
                    ],
                },
                Message {
                    role: Role::Assistant,
                    blocks: vec![
                        Block::Reasoning {
                            text: "internal thought".into(),
                            signature: None,
                        },
                        Block::RedactedReasoning {
                            data: "opaque".into(),
                        },
                        Block::Text {
                            text: "Calling tools".into(),
                        },
                        Block::ToolCall(ToolCall {
                            id: "call_1".into(),
                            name: "screenshot".into(),
                            arguments: json!({"page": 1}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                        Block::ToolCall(ToolCall {
                            id: "fc_already".into(),
                            name: "list_files".into(),
                            arguments: json!({}),
                            signature: None,
                            invalid_arguments: false,
                        }),
                    ],
                },
                Message {
                    role: Role::User,
                    blocks: vec![
                        Block::ToolResult {
                            id: "call_1".into(),
                            name: "screenshot".into(),
                            content: vec![
                                Block::Text {
                                    text: "captured".into(),
                                },
                                Block::Image {
                                    media_type: "image/jpeg".into(),
                                    data: "BBBB".into(),
                                },
                            ],
                            is_error: false,
                        },
                        Block::ToolResult {
                            id: "fc_already".into(),
                            name: "list_files".into(),
                            content: vec![Block::Text {
                                text: "a.rs\nb.rs".into(),
                            }],
                            is_error: false,
                        },
                    ],
                },
                // Unsigned reasoning-only assistant turn is skipped, merging adjacent user messages.
                Message {
                    role: Role::Assistant,
                    blocks: vec![Block::Reasoning {
                        text: "only thought".into(),
                        signature: None,
                    }],
                },
                Message::text(Role::User, "What do you see?"),
            ],
            tools: vec![crate::ToolSpec {
                name: "screenshot".into(),
                description: "Take a screenshot".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"page": {"type": "integer"}}
                }),
            }],
            options: crate::Options {
                max_output_tokens: 4096,
                temperature: Some(0.3),
                top_p: Some(0.85),
                top_k: Some(40),
                effort: Some(Effort::Max),
                ..crate::Options::default()
            },
            context_id: None,
        };

        // Official OpenAI endpoint: omits sampling, caps Max effort -> "high", sets strict: false.
        let official = request(Protocol::OpenAiResponses, "gpt-5", &req, true);
        assert_eq!(official["model"], "gpt-5");
        assert_eq!(official["stream"], true);
        assert_eq!(official["max_output_tokens"], 4096);
        assert_eq!(official["instructions"], "You are helpful.");
        assert_eq!(official["reasoning"], json!({"effort": "high"}));
        assert!(official.get("temperature").is_none());
        assert!(official.get("top_p").is_none());
        assert!(official.get("top_k").is_none());
        assert_eq!(
            official["tools"],
            json!([{
                "type": "function",
                "name": "screenshot",
                "description": "Take a screenshot",
                "parameters": {
                    "type": "object",
                    "properties": {"page": {"type": "integer"}}
                },
                "strict": false
            }])
        );

        let items = official["input"].as_array().unwrap();
        assert_eq!(items.len(), 7, "{items:#?}");
        assert_eq!(
            items[0],
            json!({
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Inspect this"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
                ]
            })
        );
        assert_eq!(
            items[1],
            json!({
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Calling tools"}]
            })
        );
        assert_eq!(
            items[2],
            json!({
                "type": "function_call",
                "id": "fc_call_1",
                "call_id": "call_1",
                "name": "screenshot",
                "arguments": "{\"page\":1}"
            })
        );
        assert_eq!(
            items[3],
            json!({
                "type": "function_call",
                "id": "fc_already",
                "call_id": "fc_already",
                "name": "list_files",
                "arguments": "{}"
            })
        );
        assert_eq!(
            items[4],
            json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "captured"
            })
        );
        assert_eq!(
            items[5],
            json!({
                "type": "function_call_output",
                "call_id": "fc_already",
                "output": "a.rs\nb.rs"
            })
        );
        // Tool result images flushed into follow-up user item, merged with trailing user prompt.
        assert_eq!(
            items[6],
            json!({
                "role": "user",
                "content": [
                    {"type": "input_image", "image_url": "data:image/jpeg;base64,BBBB"},
                    {"type": "input_text", "text": "(images returned by tool)"},
                    {"type": "input_text", "text": "What do you see?"}
                ]
            })
        );

        // Official OpenAI omits sampling even for non-fixed models like gpt-4.1.
        let official_41 = request(Protocol::OpenAiResponses, "gpt-4.1", &req, true);
        assert!(official_41.get("temperature").is_none());
        assert!(official_41.get("top_p").is_none());

        // Non-official fixed-temp models omit sampling, while flexible models forward temperature/top_p.
        for fixed in ["o3-mini", "o4-mini", "gpt-5.2", "gpt-6", "kimi-k2.5"] {
            let body = request(Protocol::OpenAiResponses, fixed, &req, false);
            assert!(body.get("temperature").is_none(), "model={fixed}");
            assert!(body.get("top_p").is_none(), "model={fixed}");
        }
        let flex = request(Protocol::OpenAiResponses, "qwen4-35b-a3b", &req, false);
        assert_eq!(flex["temperature"], 0.3);
        assert_eq!(flex["top_p"], 0.85);
        assert_eq!(flex["reasoning"], json!({"effort": "xhigh"}));

        // Effort mapping across all levels and empty system prompt omission.
        req.system.clear();
        for (effort, wire) in [
            (Effort::Off, "none"),
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Max, "high"),
        ] {
            req.options.effort = Some(effort);
            let body = request(Protocol::OpenAiResponses, "gpt-5", &req, true);
            assert!(body.get("instructions").is_none());
            assert_eq!(body["reasoning"], json!({"effort": wire}));
        }
    }

    #[test]
    fn openai_responses_decoder_streams_text_reasoning_multi_tool_and_cached_usage() {
        let mut decoder = Decoder::default();
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut usages = Vec::new();

        let frames = [
            (
                None,
                json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
            ),
            (
                None,
                json!({"type": "response.in_progress", "response": {"id": "resp_1", "status": "in_progress"}}),
            ),
            (
                None,
                json!({"type": "response.reasoning_summary_part.added", "item_id": "rs_1"}),
            ),
            (
                None,
                json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "Plan: "}),
            ),
            (
                None,
                json!({"type": "response.reasoning_text.delta", "item_id": "rs_1", "delta": "inspect files."}),
            ),
            (
                None,
                json!({"type": "response.reasoning_summary_part.done", "item_id": "rs_1"}),
            ),
            (
                None,
                json!({"type": "response.content_part.added", "item_id": "msg_1"}),
            ),
            (
                None,
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Checking "}),
            ),
            // SSE event fallback when JSON payload omits "type".
            (
                Some("response.output_text.delta"),
                json!({"item_id": "msg_1", "delta": "both files."}),
            ),
            (
                None,
                json!({"type": "response.output_text.done", "item_id": "msg_1", "text": "Checking both files."}),
            ),
            (
                None,
                json!({"type": "response.output_item.done", "item": {
                    "id": "msg_1",
                    "type": "message",
                    "content": [{"type": "output_text", "text": "Checking both files."}]
                }}),
            ),
            (
                None,
                json!({"type": "response.output_item.added", "item": {
                    "id": "fc_1",
                    "call_id": "call_1",
                    "type": "function_call",
                    "name": "read_file",
                    "arguments": ""
                }}),
            ),
            (
                None,
                json!({"type": "response.output_item.added", "item": {
                    "id": "fc_2",
                    "call_id": "call_2",
                    "type": "function_call",
                    "name": "read_file",
                    "arguments": ""
                }}),
            ),
            // Interleaved deltas for two parallel tool calls.
            (
                None,
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"path\":"}),
            ),
            (
                None,
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_2", "delta": "{\"path\":\"b.rs\"}"}),
            ),
            (
                None,
                json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "\"a.rs\"}"}),
            ),
            (
                None,
                json!({"type": "response.function_call_arguments.done", "item_id": "fc_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}),
            ),
            // Third tool call completed via output_item.done without prior deltas.
            (
                None,
                json!({"type": "response.output_item.done", "item": {
                    "id": "fc_3",
                    "call_id": "call_3",
                    "type": "function_call",
                    "name": "pwd",
                    "arguments": "{}"
                }}),
            ),
            (
                None,
                json!({"type": "response.completed", "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "output": [
                        {
                            "id": "msg_1",
                            "type": "message",
                            "content": [{"type": "output_text", "text": "Checking both files."}]
                        },
                        {
                            "id": "fc_1",
                            "call_id": "call_1",
                            "type": "function_call",
                            "name": "read_file",
                            "arguments": "{\"path\":\"a.rs\"}"
                        }
                    ],
                    "usage": {
                        "input_tokens": 150,
                        "input_tokens_details": {"cached_tokens": 90},
                        "output_tokens": 40
                    }
                }}),
            ),
        ];

        for (sse_event, frame) in frames {
            for ev in decoder
                .push_with_event(Protocol::OpenAiResponses, sse_event, &frame)
                .unwrap()
            {
                match ev {
                    Event::TextDelta(t) => streamed_text.push_str(&t),
                    Event::ReasoningDelta(r) => streamed_reasoning.push_str(&r),
                    Event::Usage(u) => usages.push(u),
                    _ => {}
                }
            }
        }

        assert_eq!(streamed_reasoning, "Plan: inspect files.");
        assert_eq!(streamed_text, "Checking both files.");
        assert_eq!(
            usages,
            vec![Usage {
                input_tokens: 60,
                output_tokens: 40,
                cache_read_tokens: 90,
            }]
        );

        let done = decoder.finish().unwrap();
        assert_eq!(done.len(), 4);
        assert!(matches!(
            &done[0],
            Event::ToolCall(c) if c.id == "call_1" && c.name == "read_file" && c.arguments["path"] == "a.rs" && !c.invalid_arguments
        ));
        assert!(matches!(
            &done[1],
            Event::ToolCall(c) if c.id == "call_2" && c.name == "read_file" && c.arguments["path"] == "b.rs" && !c.invalid_arguments
        ));
        assert!(matches!(
            &done[2],
            Event::ToolCall(c) if c.id == "call_3" && c.name == "pwd" && c.arguments == json!({}) && !c.invalid_arguments
        ));
        let Event::Done {
            reason: StopReason::ToolUse,
            blocks,
        } = &done[3]
        else {
            panic!("expected ToolUse Done event, got {:?}", done[3]);
        };
        assert_eq!(blocks.len(), 5);
        assert!(
            matches!(&blocks[0], Block::ResponsesReasoning { summary, content, .. }
                if summary == &["Plan: "] && content == &["inspect files."])
        );
        assert!(matches!(&blocks[1], Block::Text { text } if text == "Checking both files."));

        // Non-delta message output_text in output_item.done is captured once without duplicating on completed.
        let mut nodelta = Decoder::default();
        let evs = nodelta
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.output_item.done", "item": {
                    "id": "msg_9",
                    "type": "message",
                    "content": [{"type": "output_text", "text": "Direct text"}]
                }}),
            )
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert!(matches!(&evs[0], Event::TextDelta(t) if t == "Direct text"));
        let evs2 = nodelta
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.completed", "response": {
                    "status": "completed",
                    "output": [{
                        "id": "msg_9",
                        "type": "message",
                        "content": [{"type": "output_text", "text": "Direct text"}]
                    }]
                }}),
            )
            .unwrap();
        assert!(evs2.is_empty());
        let done2 = nodelta.finish().unwrap();
        assert!(matches!(
            &done2[0],
            Event::Done { reason: StopReason::EndTurn, blocks }
                if matches!(blocks.as_slice(), [Block::Text { text }] if text == "Direct text")
        ));

        // Refusal part in message item maps to StopReason::Refused.
        let mut refused = Decoder::default();
        refused
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.output_item.done", "item": {
                    "id": "msg_r",
                    "type": "message",
                    "content": [{"type": "refusal", "refusal": "Cannot comply"}]
                }}),
            )
            .unwrap();
        refused
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.completed", "response": {"status": "completed"}}),
            )
            .unwrap();
        assert!(matches!(
            refused.finish().unwrap().last(),
            Some(Event::Done {
                reason: StopReason::Refused,
                ..
            })
        ));
    }

    #[test]
    fn openai_responses_decoder_marks_incomplete_and_truncated_tool_calls_invalid() {
        // 1. Truncated JSON args + empty args under response.incomplete -> MaxTokens & invalid_arguments.
        let mut decoder = Decoder::default();
        for frame in [
            json!({"type": "response.output_item.added", "item": {
                "id": "fc_partial",
                "call_id": "call_partial",
                "type": "function_call",
                "name": "write_file",
                "arguments": ""
            }}),
            json!({"type": "response.function_call_arguments.delta", "item_id": "fc_partial", "delta": "{\"path\":\"a.rs\",\"content\":\"cut"}),
            json!({"type": "response.output_item.added", "item": {
                "id": "fc_empty",
                "call_id": "call_empty",
                "type": "function_call",
                "name": "write_file",
                "arguments": ""
            }}),
            json!({"type": "response.incomplete", "response": {
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "usage": {"input_tokens": 50, "output_tokens": 4096}
            }}),
        ] {
            decoder.push(Protocol::OpenAiResponses, &frame).unwrap();
        }
        let done = decoder.finish().unwrap();
        assert!(matches!(
            &done[0],
            Event::ToolCall(c) if c.id == "call_partial" && c.invalid_arguments
        ));
        assert!(matches!(
            &done[1],
            Event::ToolCall(c) if c.id == "call_empty" && c.invalid_arguments
        ));
        assert!(matches!(
            &done[2],
            Event::Done {
                reason: StopReason::MaxTokens,
                ..
            }
        ));

        // 2. response.incomplete with content_filter -> StopReason::Refused.
        let mut filtered = Decoder::default();
        filtered
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.incomplete", "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "content_filter"}
                }}),
            )
            .unwrap();
        assert!(matches!(
            filtered.finish().unwrap().last(),
            Some(Event::Done {
                reason: StopReason::Refused,
                ..
            })
        ));
    }

    #[test]
    fn openai_responses_decoder_classifies_failed_and_error_events() {
        let mut dec = Decoder::default();
        let overflow = dec
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.failed", "response": {
                    "status": "failed",
                    "error": {
                        "code": "context_length_exceeded",
                        "message": "Input exceeded model limit"
                    }
                }}),
            )
            .unwrap_err();
        assert!(overflow.context_overflow(), "{overflow:?}");
        assert!(!overflow.is_retryable());

        let rate_limit = dec
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.failed", "response": {
                    "status": "failed",
                    "error": {
                        "code": "rate_limit_exceeded",
                        "message": "Rate limit reached"
                    }
                }}),
            )
            .unwrap_err();
        assert!(matches!(rate_limit, Error::Http { status: 429, .. }));
        assert!(rate_limit.is_retryable());

        let server_err = dec
            .push(
                Protocol::OpenAiResponses,
                &json!({"type": "response.failed", "response": {
                    "status": "failed",
                    "error": {
                        "code": "server_error",
                        "message": "Temporary backend failure"
                    }
                }}),
            )
            .unwrap_err();
        assert!(matches!(server_err, Error::Http { status: 500, .. }));
        assert!(server_err.is_retryable());

        let flat_overflow = dec
            .push(
                Protocol::OpenAiResponses,
                &json!({
                    "type": "error",
                    "code": "context_length_exceeded",
                    "message": "Prompt too large"
                }),
            )
            .unwrap_err();
        assert!(flat_overflow.context_overflow(), "{flat_overflow:?}");

        let flat_rate_limit = dec
            .push(
                Protocol::OpenAiResponses,
                &json!({
                    "type": "error",
                    "code": "rate_limit_exceeded",
                    "message": "Slow down"
                }),
            )
            .unwrap_err();
        assert!(matches!(flat_rate_limit, Error::Http { status: 429, .. }));
        assert!(flat_rate_limit.is_retryable());
    }

    #[test]
    fn vertex_gemini_sanitizes_tool_schemas_into_openapi_parameters() {
        let req = Request {
            system: "sys".into(),
            messages: vec![Message::text(Role::User, "hi")],
            tools: vec![crate::ToolSpec {
                name: "search".into(),
                description: "search files".into(),
                parameters: json!({
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "$id": "urn:search",
                    "type": "object",
                    "additionalProperties": false,
                    "x-octos-internal": true,
                    "properties": {
                        "query": {
                            "type": ["string", "null"],
                            "description": "search query",
                            "exclusiveMinimum": 1
                        },
                        "mode": {
                            "anyOf": [
                                {"type": "string", "enum": ["fast", "deep"]},
                                {"type": "null"}
                            ],
                            "description": "search mode"
                        },
                        "tags": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "additionalProperties": false
                            }
                        },
                        "bad_enum": {
                            "type": "integer",
                            "enum": [1, 2, 3],
                            "minimum": 1
                        },
                        "additionalProperties": {
                            "type": "boolean",
                            "description": "a literal tool parameter named additionalProperties"
                        }
                    },
                    "required": ["query"]
                }),
            }],
            options: crate::Options {
                max_output_tokens: 1024,
                ..crate::Options::default()
            },
            context_id: None,
        };

        let body = request(Protocol::VertexGemini, "gemini-2.5-pro", &req, true);
        let decl = &body["tools"][0]["functionDeclarations"][0];
        assert!(decl.get("parametersJsonSchema").is_none());
        let params = &decl["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("$id").is_none());
        assert!(params.get("additionalProperties").is_none());
        assert!(params.get("x-octos-internal").is_none());
        assert_eq!(params["type"], "object");
        assert_eq!(params["required"], json!(["query"]));

        // Array type ["string", "null"] -> type: "string", nullable: true; unsupported keywords stripped.
        assert_eq!(params["properties"]["query"]["type"], "string");
        assert_eq!(params["properties"]["query"]["nullable"], true);
        assert!(
            params["properties"]["query"]
                .get("exclusiveMinimum")
                .is_none()
        );

        // anyOf with null branch simplifies to scalar + nullable: true.
        assert_eq!(params["properties"]["mode"]["type"], "string");
        assert_eq!(params["properties"]["mode"]["nullable"], true);
        assert_eq!(
            params["properties"]["mode"]["enum"],
            json!(["fast", "deep"])
        );
        assert!(params["properties"]["mode"].get("anyOf").is_none());

        // Nested array items sanitized.
        assert_eq!(params["properties"]["tags"]["items"]["type"], "string");
        assert!(
            params["properties"]["tags"]["items"]
                .get("additionalProperties")
                .is_none()
        );

        // Non-string enum stripped, numeric minimum preserved.
        assert!(params["properties"]["bad_enum"].get("enum").is_none());
        assert_eq!(params["properties"]["bad_enum"]["minimum"], 1);

        // Property literally named `additionalProperties` is preserved verbatim.
        assert_eq!(
            params["properties"]["additionalProperties"]["type"],
            "boolean"
        );

        // VertexGemini reuses Gemini SSE decoder.
        let mut decoder = Decoder::default();
        let events = decoder
            .push(
                Protocol::VertexGemini,
                &json!({"candidates":[{"content":{"parts":[{"text":"hello vertex"}]},"finishReason":"STOP"}]}),
            )
            .unwrap();
        assert!(matches!(&events[0], Event::TextDelta(t) if t == "hello vertex"));
        let done = decoder.finish().unwrap();
        assert!(matches!(
            &done[0],
            Event::Done {
                reason: StopReason::EndTurn,
                ..
            }
        ));
    }

    #[test]
    fn vertex_anthropic_inserts_version_omits_model_and_parses_at_suffix() {
        let req = Request {
            system: "sys".into(),
            messages: vec![Message::text(Role::User, "hello")],
            tools: Vec::new(),
            options: crate::Options {
                max_output_tokens: 4096,
                temperature: Some(0.5),
                effort: Some(Effort::High),
                ..crate::Options::default()
            },
            context_id: None,
        };

        let body = request(
            Protocol::VertexAnthropic,
            "claude-opus-4-6@20260205",
            &req,
            true,
        );
        assert!(body.get("model").is_none());
        assert_eq!(body["anthropic_version"], "vertex-2023-10-16");
        assert_eq!(body["stream"], true);
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert!(body.get("temperature").is_none());

        // VertexAnthropic reuses Anthropic SSE decoder.
        let mut decoder = Decoder::default();
        for frame in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi claude"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        ] {
            decoder.push(Protocol::VertexAnthropic, &frame).unwrap();
        }
        let done = decoder.finish().unwrap();
        assert!(matches!(
            &done[0],
            Event::Done {
                reason: StopReason::EndTurn,
                blocks
            } if matches!(&blocks[0], Block::Text { text } if text == "hi claude")
        ));
    }
}

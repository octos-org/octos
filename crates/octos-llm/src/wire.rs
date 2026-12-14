use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{
    Block, Effort, Error, Event, Message, Protocol, Request, Role, StopReason, ToolCall, Usage,
};

pub(crate) fn request(protocol: Protocol, model: &str, input: &Request, official: bool) -> Value {
    let options = &input.options;
    let max = if options.max_output_tokens == 0 {
        8192
    } else {
        options.max_output_tokens
    };
    match protocol {
        Protocol::OpenAi => {
            let mut messages = Vec::new();
            if !input.system.is_empty() {
                messages.push(json!({"role":"system","content":input.system}));
            }
            for message in &input.messages {
                openai_message(message, &mut messages);
            }
            let mut body = json!({"model":model,"stream":true,
                "stream_options":{"include_usage":true},"messages":messages});
            // Local Chat Completions adapters commonly accept max_tokens.
            body[if official {
                "max_completion_tokens"
            } else {
                "max_tokens"
            }] = json!(max);
            if let Some(temperature) = options.temperature {
                body["temperature"] = json!(temperature);
            }
            if let Some(top_p) = options.top_p {
                body["top_p"] = json!(top_p);
            }
            if !official && let Some(top_k) = options.top_k {
                body["top_k"] = json!(top_k);
            }
            if let Some(effort) = options.effort {
                body["reasoning_effort"] = json!(match effort {
                    Effort::Off if official => "none",
                    Effort::Off => "off",
                    Effort::Low => "low",
                    Effort::Medium => "medium",
                    Effort::High => "high",
                    Effort::Max if official || model.to_ascii_lowercase().starts_with("qwen4") =>
                        "xhigh",
                    Effort::Max => "max",
                });
            }
            if !input.tools.is_empty() {
                body["tools"] =
                    json!(input.tools.iter().map(|t| json!({
                    "type":"function","function":{"name":t.name,"description":t.description,
                    "parameters":t.parameters}
                })).collect::<Vec<_>>());
            }
            body
        }
        Protocol::Anthropic => {
            let mut messages: Vec<_> = input
                .messages
                .iter()
                .filter_map(|m| {
                    let content: Vec<_> = m.blocks.iter().filter_map(anthropic_block).collect();
                    (!content.is_empty()).then(|| json!({"role":role(m.role),"content":content}))
                })
                .collect();
            mark_last_anthropic_cache_breakpoint(&mut messages);
            let mut body =
                json!({"model":model,"stream":true,"max_tokens":max,"messages":messages});
            if !input.system.is_empty() {
                body["system"] = json!([{"type":"text","text":input.system,"cache_control":{"type":"ephemeral"}}]);
            }
            let thinking = options.effort.filter(|e| *e != Effort::Off);
            let is_qwen4 = model.to_ascii_lowercase().starts_with("qwen4");
            if is_qwen4 && let Some(effort) = thinking {
                body["thinking"] = json!({"type":"adaptive"});
                body["output_config"] = json!({"effort":match effort {
                    Effort::Low => "low",
                    Effort::Medium | Effort::High => "high",
                    Effort::Max => "xhigh",
                    Effort::Off => unreachable!(),
                }});
            } else if official
                && (model.starts_with("claude-opus-4-6")
                    || model.starts_with("claude-sonnet-4-6")
                    || model.starts_with("claude-opus-4-7")
                    || model.starts_with("claude-opus-4-8"))
                && let Some(effort) = thinking
            {
                body["thinking"] = json!({"type":"adaptive"});
                body["output_config"] = json!({"effort":match effort {
                    Effort::Low => "low", Effort::Medium => "medium",
                    Effort::High => "high", Effort::Max => "max", Effort::Off => unreachable!(),
                }});
            } else if let Some(effort) = thinking
                && max >= 1536
            {
                let budget = match effort {
                    Effort::Low => 1024,
                    Effort::Medium => 2048,
                    Effort::High => 4096,
                    Effort::Max => 8192,
                    Effort::Off => unreachable!(),
                };
                body["thinking"] =
                    json!({"type":"enabled","budget_tokens":budget.min(max - (max / 4).max(512))});
            } else if options.effort.is_some() {
                body["thinking"] = json!({"type":"disabled"});
            }
            // Claude restricts sampling with thinking enabled; compatible endpoints define their own behavior.
            if !official || thinking.is_none() {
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
            }
            body
        }
        Protocol::Gemini => {
            let contents: Vec<_> = input.messages.iter().filter_map(gemini_message).collect();
            let mut generation = json!({"maxOutputTokens":max});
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
                let flash = model.contains("flash");
                generation["thinkingConfig"] = if model.starts_with("gemini-3") {
                    json!({"includeThoughts":effort != Effort::Off, "thinkingLevel":match effort {
                        Effort::Off if flash => "minimal",
                        Effort::Off | Effort::Low => "low",
                        Effort::Medium if flash => "medium",
                        Effort::Medium | Effort::High | Effort::Max => "high",
                    }})
                } else {
                    json!({"includeThoughts":effort != Effort::Off, "thinkingBudget":match effort {
                        Effort::Off if model.contains("pro") => 128,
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
                body["tools"] = json!([{"functionDeclarations":input.tools.iter().map(|t| json!({
                    "name":t.name,"description":t.description,"parametersJsonSchema":t.parameters
                })).collect::<Vec<_>>()}]);
            }
            body
        }
        Protocol::Oasp => crate::oasp::build_submit_params(model, input),
    }
}

fn role(role: Role) -> &'static str {
    match role {
        Role::Assistant => "assistant",
        Role::User => "user",
    }
}

fn openai_message(message: &Message, out: &mut Vec<Value>) {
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
            Block::RedactedReasoning { .. } => {}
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
        if !reasoning.is_empty() {
            value["reasoning_content"] = json!(reasoning);
        }
    }
    out.push(value);
}

fn image_url(media_type: &str, data: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":format!("data:{media_type};base64,{data}")}})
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

fn anthropic_block(block: &Block) -> Option<Value> {
    Some(match block {
        Block::Text { text } if !text.is_empty() => json!({"type":"text","text":text}),
        Block::Image { media_type, data } => json!({
            "type":"image","source":{"type":"base64","media_type":media_type,"data":data}
        }),
        Block::Reasoning {
            text,
            signature: Some(signature),
        } => {
            json!({"type":"thinking","thinking":text,"signature":signature})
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
            "content":content.iter().filter_map(anthropic_block).collect::<Vec<_>>()
        }),
        _ => return None,
    })
}

fn gemini_message(message: &Message) -> Option<Value> {
    let mut parts = Vec::new();
    let mut images = Vec::new();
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
                let mut part = json!({"functionCall":{"name":call.name,"args":call.arguments}});
                if !call.id.starts_with("gemini-") {
                    part["functionCall"]["id"] = json!(call.id);
                }
                if let Some(signature) = &call.signature {
                    part["thoughtSignature"] = json!(signature);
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
    (!parts.is_empty()).then(|| {
        json!({
            "role":if message.role == Role::Assistant { "model" } else { "user" },
            "parts":parts
        })
    })
}

#[derive(Default)]
pub(crate) struct Decoder {
    blocks: BTreeMap<usize, Block>,
    arguments: BTreeMap<usize, String>,
    pub(crate) reason: Option<StopReason>,
    usage: Usage,
}

impl Decoder {
    pub(crate) fn push(&mut self, protocol: Protocol, value: &Value) -> Result<Vec<Event>, Error> {
        if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider rejected stream")
                .to_owned();
            let kind = err["type"].as_str().unwrap_or_default();
            return Err(match kind {
                "overloaded_error" => Error::Http {
                    status: 529,
                    message,
                },
                "rate_limit_error" => Error::Http {
                    status: 429,
                    message,
                },
                "api_error" => Error::Interrupted(message),
                _ => Error::Protocol(message),
            });
        }
        let mut events = Vec::new();
        match protocol {
            Protocol::OpenAi => self.openai(value, &mut events),
            Protocol::Anthropic => self.anthropic(value, &mut events),
            Protocol::Gemini => self.gemini(value, &mut events),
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
            self.usage = Usage {
                input_tokens: usage["prompt_tokens"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_sub(cache),
                output_tokens: number(usage, "completion_tokens"),
                cache_read_tokens: cache,
            };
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
                    if !text(part, "id").is_empty() {
                        call.id = text(part, "id").into();
                    }
                    call.name.push_str(text(&part["function"], "name"));
                    self.arguments
                        .entry(index)
                        .or_default()
                        .push_str(text(&part["function"], "arguments"));
                }
            }
        }
        if let Some(stop) = choice["finish_reason"].as_str() {
            self.reason = Some(stop_reason(stop));
        }
    }

    fn anthropic(&mut self, v: &Value, events: &mut Vec<Event>) {
        let index = number(v, "index") as usize;
        match text(v, "type") {
            "message_start" => self.anthropic_usage(&v["message"]["usage"], events),
            "message_delta" => {
                self.anthropic_usage(&v["usage"], events);
                if let Some(stop) = v["delta"]["stop_reason"].as_str() {
                    self.reason = Some(stop_reason(stop));
                }
            }
            "content_block_start" => {
                let b = &v["content_block"];
                match text(b, "type") {
                    "text" => self.delta(index, text(b, "text"), false, events),
                    "thinking" => {
                        self.blocks.insert(
                            index,
                            Block::Reasoning {
                                text: String::new(),
                                signature: None,
                            },
                        );
                        self.delta(index, text(b, "thinking"), true, events);
                    }
                    "redacted_thinking" => {
                        self.blocks.insert(
                            index,
                            Block::RedactedReasoning {
                                data: text(b, "data").into(),
                            },
                        );
                    }
                    "tool_use" => {
                        self.blocks.insert(
                            index,
                            Block::ToolCall(ToolCall {
                                id: text(b, "id").into(),
                                name: text(b, "name").into(),
                                arguments: b.get("input").cloned().unwrap_or_else(|| json!({})),
                                invalid_arguments: true,
                                signature: None,
                            }),
                        );
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(Block::ToolCall(call)) = self.blocks.get_mut(&index) {
                    call.invalid_arguments = false;
                }
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match text(d, "type") {
                    "text_delta" => self.delta(index, text(d, "text"), false, events),
                    "thinking_delta" => self.delta(index, text(d, "thinking"), true, events),
                    "input_json_delta" => self
                        .arguments
                        .entry(index)
                        .or_default()
                        .push_str(text(d, "partial_json")),
                    "signature_delta" => {
                        if let Some(Block::Reasoning { signature, .. }) =
                            self.blocks.get_mut(&index)
                        {
                            signature
                                .get_or_insert_with(String::new)
                                .push_str(text(d, "signature"));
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
        if let Some(input) = usage["input_tokens"].as_u64() {
            self.usage.input_tokens =
                input.saturating_add(number(usage, "cache_creation_input_tokens"));
        }
        if let Some(cache) = usage["cache_read_input_tokens"].as_u64() {
            self.usage.cache_read_tokens = cache;
        }
        if let Some(output) = usage["output_tokens"].as_u64() {
            self.usage.output_tokens = output;
        }
        events.push(Event::Usage(self.usage));
    }

    fn gemini(&mut self, v: &Value, events: &mut Vec<Event>) {
        if let Some(usage) = v.get("usageMetadata") {
            let cache = number(usage, "cachedContentTokenCount");
            self.usage = Usage {
                input_tokens: number(usage, "promptTokenCount").saturating_sub(cache),
                output_tokens: number(usage, "candidatesTokenCount")
                    .saturating_add(number(usage, "thoughtsTokenCount")),
                cache_read_tokens: cache,
            };
            events.push(Event::Usage(self.usage));
        }
        let candidate = &v["candidates"][0];
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                let new_index = self.blocks.len();
                if let Some(call) = part.get("functionCall") {
                    self.blocks.insert(
                        new_index,
                        Block::ToolCall(ToolCall {
                            id: call["id"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| format!("gemini-{new_index}")),
                            name: text(call, "name").into(),
                            arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
                            signature: part["thoughtSignature"].as_str().map(str::to_owned),
                            invalid_arguments: false,
                        }),
                    );
                } else if let Some(delta) = part["text"].as_str() {
                    let thought = part["thought"].as_bool().unwrap_or_default();
                    let signature = part["thoughtSignature"].as_str();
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
                    if let Some(signature) = signature
                        && let Some(Block::Reasoning {
                            signature: stored, ..
                        }) = self.blocks.get_mut(&index)
                    {
                        *stored = Some(signature.into());
                    }
                }
            }
        }
        if let Some(stop) = candidate["finishReason"].as_str() {
            self.reason = Some(stop_reason(stop));
        } else if v["promptFeedback"]["blockReason"].is_string() {
            self.reason = Some(StopReason::Refused);
        }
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
}

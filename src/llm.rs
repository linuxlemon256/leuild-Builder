use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use ureq::tls::{TlsConfig, TlsProvider};

use crate::config::{
    AgentConfig, ApiProtocol, is_loopback_url, validate_http_url, validate_model_name,
};
use crate::error::{AgentError, Result};
use crate::provider::{
    AgentAction, LocalRuleProvider, Provider, ProviderRequest, Role, ToolCall,
    normalize_tool_arguments,
};

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const MAX_ERROR_SNIPPET_CHARS: usize = 320;

/// Multi-protocol HTTP LLM provider supporting OpenAI-compatible, Gemini native,
/// and Anthropic native APIs with full single- and multi-tool calling round trips.
pub struct HttpLlmProvider {
    protocol: ApiProtocol,
    base_url: String,
    api_key: Option<String>,
    timeout_secs: u64,
    max_tokens: u32,
    http: ureq::Agent,
}

impl fmt::Debug for HttpLlmProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_state = if self.api_key.as_deref().is_some_and(|k| !k.is_empty()) {
            "<redacted>"
        } else {
            "<unset>"
        };
        f.debug_struct("HttpLlmProvider")
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &key_state)
            .field("timeout_secs", &self.timeout_secs)
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

impl HttpLlmProvider {
    /// Constructs a validated remote HTTP provider from [`AgentConfig`].
    pub fn from_config(config: &AgentConfig) -> Result<Self> {
        config.validate()?;
        if !config.protocol.is_remote() {
            return Err(AgentError::Config(
                "HttpLlmProvider requires a remote protocol (openai, gemini, or anthropic)"
                    .to_string(),
            ));
        }

        let base_url = config.effective_base_url();
        validate_http_url(&base_url)?;

        let api_key = config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);

        let key_optional =
            config.protocol == ApiProtocol::OpenAiCompatible && is_loopback_url(&base_url);
        if api_key.is_none() && !key_optional {
            let env_hint = config
                .protocol
                .standard_key_env()
                .map(|e| format!("LEUILD_API_KEY or {e}"))
                .unwrap_or_else(|| "LEUILD_API_KEY".to_string());
            return Err(AgentError::Config(format!(
                "API key is required for protocol '{}' (set {env_hint})",
                config.protocol
            )));
        }

        // Intentionally use `ring` to keep pure-Rust/MSVC builds free of CMake/NASM (`aws-lc-sys`).
        #[allow(deprecated)]
        let crypto_provider = rustls::crypto::ring::default_provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(Arc::new(crypto_provider))
            .build();

        // Disable HTTP redirects so API key headers (`x-goog-api-key`, `x-api-key`,
        // `Authorization`) can never be forwarded to an unintended host.
        let http_config = ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_secs(config.timeout_secs)))
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(tls)
            .build();

        Ok(Self {
            protocol: config.protocol,
            base_url,
            api_key,
            timeout_secs: config.timeout_secs,
            max_tokens: config.max_tokens,
            http: ureq::Agent::new_with_config(http_config),
        })
    }

    pub fn protocol(&self) -> ApiProtocol {
        self.protocol
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn endpoint_url(&self, model: &str) -> Result<String> {
        validate_model_name(model, self.protocol)?;
        let url = match self.protocol {
            ApiProtocol::LocalRule => String::new(),
            ApiProtocol::OpenAiCompatible => {
                if self.base_url.ends_with("/chat/completions") {
                    self.base_url.clone()
                } else {
                    format!("{}/chat/completions", self.base_url)
                }
            }
            ApiProtocol::Gemini => {
                if self.base_url.ends_with(":generateContent") {
                    self.base_url.clone()
                } else {
                    let model_path = model.trim().strip_prefix("models/").unwrap_or(model.trim());
                    format!("{}/models/{model_path}:generateContent", self.base_url)
                }
            }
            ApiProtocol::Anthropic => {
                if self.base_url.ends_with("/messages") {
                    self.base_url.clone()
                } else {
                    format!("{}/messages", self.base_url)
                }
            }
        };
        Ok(url)
    }

    fn redact(&self, text: &str) -> String {
        match self.api_key.as_deref() {
            Some(key) if !key.is_empty() => text.replace(key, "<redacted>"),
            _ => text.to_string(),
        }
    }
}

impl Provider for HttpLlmProvider {
    fn name(&self) -> &str {
        self.protocol.as_str()
    }

    fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction> {
        let url = self.endpoint_url(request.model)?;
        let payload = match self.protocol {
            ApiProtocol::OpenAiCompatible => build_openai_request(request, self.max_tokens),
            ApiProtocol::Gemini => build_gemini_request(request, self.max_tokens),
            ApiProtocol::Anthropic => build_anthropic_request(request, self.max_tokens),
            ApiProtocol::LocalRule => {
                return Err(AgentError::Provider(
                    "LocalRule cannot be executed through HttpLlmProvider".to_string(),
                ));
            }
        };

        let mut req = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json");

        match self.protocol {
            ApiProtocol::OpenAiCompatible => {
                if let Some(key) = &self.api_key {
                    req = req.header("Authorization", &format!("Bearer {key}"));
                }
            }
            ApiProtocol::Gemini => {
                if let Some(key) = &self.api_key {
                    req = req.header("x-goog-api-key", key);
                }
            }
            ApiProtocol::Anthropic => {
                req = req.header("anthropic-version", ANTHROPIC_API_VERSION);
                if let Some(key) = &self.api_key {
                    req = req.header("x-api-key", key);
                }
            }
            ApiProtocol::LocalRule => {}
        }

        let mut response = req.send_json(&payload).map_err(|err| {
            AgentError::Provider(self.redact(&format!(
                "{} request failed: {err}",
                self.protocol
            )))
        })?;

        let status = response.status().as_u16();
        let body_text = response.body_mut().read_to_string().map_err(|err| {
            AgentError::Provider(self.redact(&format!(
                "failed reading {} response body: {err}",
                self.protocol
            )))
        })?;

        if !(200..300).contains(&status) {
            let summary = extract_upstream_error(&body_text);
            return Err(AgentError::Provider(self.redact(&format!(
                "{} API returned HTTP {status}: {summary}",
                self.protocol
            ))));
        }

        let parsed: Value = serde_json::from_str(&body_text).map_err(|err| {
            AgentError::Provider(format!(
                "invalid JSON response from {} API: {err}",
                self.protocol
            ))
        })?;

        match self.protocol {
            ApiProtocol::OpenAiCompatible => parse_openai_response(&parsed),
            ApiProtocol::Gemini => parse_gemini_response(&parsed),
            ApiProtocol::Anthropic => parse_anthropic_response(&parsed),
            ApiProtocol::LocalRule => Err(AgentError::Provider(
                "unexpected LocalRule protocol".to_string(),
            )),
        }
    }
}

/// Runtime provider selector supporting offline rules and remote LLM APIs uniformly.
#[derive(Debug)]
pub enum DynamicProvider {
    Local(LocalRuleProvider),
    Remote(HttpLlmProvider),
}

impl DynamicProvider {
    pub fn from_config(config: &AgentConfig) -> Result<Self> {
        match config.protocol {
            ApiProtocol::LocalRule => Ok(Self::Local(LocalRuleProvider)),
            ApiProtocol::OpenAiCompatible | ApiProtocol::Gemini | ApiProtocol::Anthropic => {
                Ok(Self::Remote(HttpLlmProvider::from_config(config)?))
            }
        }
    }
}

impl Provider for DynamicProvider {
    fn name(&self) -> &str {
        match self {
            Self::Local(p) => p.name(),
            Self::Remote(p) => p.name(),
        }
    }

    fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction> {
        match self {
            Self::Local(p) => p.next_action(request),
            Self::Remote(p) => p.next_action(request),
        }
    }
}

/// Builds an OpenAI-compatible `/v1/chat/completions` JSON request body.
pub fn build_openai_request(request: &ProviderRequest<'_>, max_tokens: u32) -> Value {
    let mut messages = Vec::with_capacity(request.messages.len());
    let mut call_seq: usize = 0;
    let mut pending_call_ids: VecDeque<String> = VecDeque::new();
    let mut last_call_id = "call_1".to_string();

    for msg in request.messages {
        match msg.role {
            Role::System => messages.push(json!({
                "role": "system",
                "content": msg.content,
            })),
            Role::User => messages.push(json!({
                "role": "user",
                "content": msg.content,
            })),
            Role::Assistant => {
                let calls = msg.effective_tool_calls();
                if !calls.is_empty() {
                    pending_call_ids.clear();
                    let mut tool_calls_json = Vec::with_capacity(calls.len());
                    for call in calls {
                        call_seq += 1;
                        let call_id = call
                            .call_id
                            .unwrap_or_else(|| format!("call_{call_seq}"));
                        last_call_id = call_id.clone();
                        pending_call_ids.push_back(call_id.clone());
                        let args_obj = normalize_tool_arguments(call.arguments);
                        tool_calls_json.push(json!({
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": args_obj.to_string(),
                            }
                        }));
                    }
                    let content_val = if msg.content.trim().is_empty() {
                        Value::Null
                    } else {
                        json!(msg.content)
                    };
                    messages.push(json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": tool_calls_json,
                    }));
                } else {
                    messages.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                }
            }
            Role::Tool => {
                let call_id = if let Some(explicit) = msg.tool_call_id.clone() {
                    if let Some(pos) = pending_call_ids.iter().position(|id| id == &explicit) {
                        pending_call_ids.remove(pos);
                    }
                    explicit
                } else {
                    pending_call_ids
                        .pop_front()
                        .unwrap_or_else(|| last_call_id.clone())
                };
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": msg.content,
                }));
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(request.model));
    body.insert("max_tokens".to_string(), json!(max_tokens));
    body.insert("messages".to_string(), Value::Array(messages));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.parameters_schema,
                    }
                })
            })
            .collect();
        body.insert("tools".to_string(), Value::Array(tools));
    }

    Value::Object(body)
}

/// Parses an OpenAI-compatible `/v1/chat/completions` JSON response body.
pub fn parse_openai_response(body: &Value) -> Result<AgentAction> {
    let message = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| {
            AgentError::Provider("openai response missing choices[0].message".to_string())
        })?;

    let text = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let assistant_text = (!text.trim().is_empty()).then_some(text.clone());

    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array)
        && !tool_calls.is_empty()
    {
        let mut parsed_calls = Vec::with_capacity(tool_calls.len());
        for tc in tool_calls {
            let call_id = tc.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
            let func = tc.get("function").ok_or_else(|| {
                AgentError::Provider("openai tool_call missing function field".to_string())
            })?;
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| {
                    AgentError::Provider("openai tool_call missing function name".to_string())
                })?
                .to_string();

            let arguments = match func.get("arguments") {
                Some(Value::String(raw_json)) => match serde_json::from_str::<Value>(raw_json) {
                    Ok(parsed) => normalize_tool_arguments(parsed),
                    Err(_) if raw_json.trim().is_empty() => json!({}),
                    Err(_) => json!({ "input": raw_json }),
                },
                Some(other) => normalize_tool_arguments(other.clone()),
                None => json!({}),
            };

            parsed_calls.push(ToolCall {
                call_id,
                name,
                arguments,
                thought_signature: None,
            });
        }

        return Ok(AgentAction::ToolCalls {
            assistant_text,
            calls: parsed_calls,
        });
    }

    if text.trim().is_empty() {
        return Err(AgentError::Provider(
            "openai response contained neither tool_calls nor text content".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(text))
}

/// Builds a Gemini native `v1beta` `generateContent` JSON request body using
/// `parametersJsonSchema`, grouped parallel `functionCall`/`functionResponse` parts,
/// and preserving optional `thoughtSignature` & `id` fields.
pub fn build_gemini_request(request: &ProviderRequest<'_>, max_tokens: u32) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    let push_content = |contents: &mut Vec<Value>, role: &str, mut parts: Vec<Value>| {
        if let Some(last) = contents.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let Some(existing_parts) = last.get_mut("parts").and_then(Value::as_array_mut)
        {
            existing_parts.append(&mut parts);
            return;
        }
        contents.push(json!({
            "role": role,
            "parts": parts,
        }));
    };

    for msg in request.messages {
        match msg.role {
            Role::System => {
                system_parts.push(json!({ "text": msg.content }));
            }
            Role::User => {
                push_content(&mut contents, "user", vec![json!({ "text": msg.content })]);
            }
            Role::Assistant => {
                let calls = msg.effective_tool_calls();
                if !calls.is_empty() {
                    let mut parts = Vec::with_capacity(calls.len() + 1);
                    if !msg.content.trim().is_empty() {
                        parts.push(json!({ "text": msg.content }));
                    }
                    for call in calls {
                        let mut fc = Map::new();
                        fc.insert("name".to_string(), json!(call.name));
                        fc.insert("args".to_string(), normalize_tool_arguments(call.arguments));
                        if let Some(call_id) = &call.call_id {
                            fc.insert("id".to_string(), json!(call_id));
                        }
                        let mut part = Map::new();
                        part.insert("functionCall".to_string(), Value::Object(fc));
                        if let Some(sig) = &call.thought_signature {
                            part.insert("thoughtSignature".to_string(), json!(sig));
                        }
                        parts.push(Value::Object(part));
                    }
                    push_content(&mut contents, "model", parts);
                } else {
                    push_content(&mut contents, "model", vec![json!({ "text": msg.content })]);
                }
            }
            Role::Tool => {
                let tool_name = msg.tool_name.as_deref().unwrap_or("tool");
                let mut fr = Map::new();
                fr.insert("name".to_string(), json!(tool_name));
                fr.insert("response".to_string(), json!({ "output": msg.content }));
                if let Some(call_id) = &msg.tool_call_id {
                    fr.insert("id".to_string(), json!(call_id));
                }
                push_content(
                    &mut contents,
                    "user",
                    vec![json!({ "functionResponse": Value::Object(fr) })],
                );
            }
        }
    }

    let mut body = Map::new();
    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            json!({ "parts": system_parts }),
        );
    }
    body.insert("contents".to_string(), Value::Array(contents));
    body.insert(
        "generationConfig".to_string(),
        json!({ "maxOutputTokens": max_tokens }),
    );

    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parametersJsonSchema": spec.parameters_schema,
                })
            })
            .collect();
        body.insert(
            "tools".to_string(),
            json!([{ "functionDeclarations": declarations }]),
        );
    }

    Value::Object(body)
}

/// Parses a Gemini native `generateContent` JSON response body.
pub fn parse_gemini_response(body: &Value) -> Result<AgentAction> {
    let parts = body
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AgentError::Provider("gemini response missing candidates[0].content.parts".to_string())
        })?;

    let mut calls = Vec::new();
    let mut visible_texts = Vec::new();

    for part in parts {
        if let Some(fc) = part.get("functionCall") {
            let name = fc
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| {
                    AgentError::Provider("gemini functionCall missing name".to_string())
                })?
                .to_string();
            let call_id = fc
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let thought_signature = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let arguments = fc
                .get("args")
                .cloned()
                .map(normalize_tool_arguments)
                .unwrap_or_else(|| json!({}));
            calls.push(ToolCall {
                call_id,
                name,
                arguments,
                thought_signature,
            });
        } else if part.get("thought").and_then(Value::as_bool) != Some(true)
            && let Some(t) = part.get("text").and_then(Value::as_str)
            && !t.trim().is_empty()
        {
            visible_texts.push(t);
        }
    }

    let joined_text = visible_texts.join("\n");
    let assistant_text = (!joined_text.trim().is_empty()).then_some(joined_text.clone());

    if !calls.is_empty() {
        return Ok(AgentAction::ToolCalls {
            assistant_text,
            calls,
        });
    }

    if joined_text.trim().is_empty() {
        return Err(AgentError::Provider(
            "gemini response contained neither functionCall nor text parts".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(joined_text))
}

/// Builds an Anthropic native `/v1/messages` JSON request body with grouped
/// parallel `tool_use` / `tool_result` content blocks.
pub fn build_anthropic_request(request: &ProviderRequest<'_>, max_tokens: u32) -> Value {
    let mut system_blocks = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut call_seq: usize = 0;
    let mut pending_call_ids: VecDeque<String> = VecDeque::new();
    let mut last_call_id = "toolu_1".to_string();

    let push_blocks =
        |messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>, is_tool_result: bool| {
            if let Some(last) = messages.last_mut()
                && last.get("role").and_then(Value::as_str) == Some(role)
            {
                let existing = match last.get_mut("content") {
                    Some(Value::Array(arr)) => arr,
                    Some(Value::String(existing_text)) => {
                        let initial = vec![json!({ "type": "text", "text": existing_text.clone() })];
                        last["content"] = Value::Array(initial);
                        last.get_mut("content")
                            .and_then(Value::as_array_mut)
                            .expect("just set array")
                    }
                    _ => {
                        last["content"] = Value::Array(blocks);
                        return;
                    }
                };
                if is_tool_result {
                    // Anthropic requires all `tool_result` blocks to precede plain text blocks
                    // inside a merged `user` message.
                    let insert_at = existing
                        .iter()
                        .take_while(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                        .count();
                    for (offset, block) in blocks.into_iter().enumerate() {
                        existing.insert(insert_at + offset, block);
                    }
                } else {
                    existing.append(&mut blocks);
                }
                return;
            }
            messages.push(json!({
                "role": role,
                "content": blocks,
            }));
        };

    for msg in request.messages {
        match msg.role {
            Role::System => system_blocks.push(msg.content.as_str()),
            Role::User => {
                push_blocks(
                    &mut messages,
                    "user",
                    vec![json!({ "type": "text", "text": msg.content })],
                    false,
                );
            }
            Role::Assistant => {
                let calls = msg.effective_tool_calls();
                if !calls.is_empty() {
                    pending_call_ids.clear();
                    let mut blocks = Vec::with_capacity(calls.len() + 1);
                    if !msg.content.trim().is_empty() {
                        blocks.push(json!({ "type": "text", "text": msg.content }));
                    }
                    for call in calls {
                        call_seq += 1;
                        let call_id = call
                            .call_id
                            .unwrap_or_else(|| format!("toolu_{call_seq}"));
                        last_call_id = call_id.clone();
                        pending_call_ids.push_back(call_id.clone());
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": call.name,
                            "input": normalize_tool_arguments(call.arguments),
                        }));
                    }
                    push_blocks(&mut messages, "assistant", blocks, false);
                } else {
                    push_blocks(
                        &mut messages,
                        "assistant",
                        vec![json!({ "type": "text", "text": msg.content })],
                        false,
                    );
                }
            }
            Role::Tool => {
                let call_id = if let Some(explicit) = msg.tool_call_id.clone() {
                    if let Some(pos) = pending_call_ids.iter().position(|id| id == &explicit) {
                        pending_call_ids.remove(pos);
                    }
                    explicit
                } else {
                    pending_call_ids
                        .pop_front()
                        .unwrap_or_else(|| last_call_id.clone())
                };
                push_blocks(
                    &mut messages,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": msg.content,
                    })],
                    true,
                );
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(request.model));
    body.insert("max_tokens".to_string(), json!(max_tokens));
    if !system_blocks.is_empty() {
        body.insert("system".to_string(), json!(system_blocks.join("\n\n")));
    }
    body.insert("messages".to_string(), Value::Array(messages));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.parameters_schema,
                })
            })
            .collect();
        body.insert("tools".to_string(), Value::Array(tools));
    }

    Value::Object(body)
}

/// Parses an Anthropic native `/v1/messages` JSON response body.
pub fn parse_anthropic_response(body: &Value) -> Result<AgentAction> {
    let blocks = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AgentError::Provider("anthropic response missing content array".to_string())
        })?;

    let mut calls = Vec::new();
    let mut texts = Vec::new();

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => {
                let call_id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.trim().is_empty())
                    .ok_or_else(|| {
                        AgentError::Provider("anthropic tool_use block missing name".to_string())
                    })?
                    .to_string();
                let arguments = block
                    .get("input")
                    .cloned()
                    .map(normalize_tool_arguments)
                    .unwrap_or_else(|| json!({}));
                calls.push(ToolCall {
                    call_id,
                    name,
                    arguments,
                    thought_signature: None,
                });
            }
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    texts.push(t);
                }
            }
            _ => {}
        }
    }

    let joined_text = texts.join("\n");
    let assistant_text = (!joined_text.trim().is_empty()).then_some(joined_text.clone());

    if !calls.is_empty() {
        return Ok(AgentAction::ToolCalls {
            assistant_text,
            calls,
        });
    }

    if joined_text.trim().is_empty() {
        return Err(AgentError::Provider(
            "anthropic response contained neither tool_use nor text blocks".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(joined_text))
}

fn extract_upstream_error(body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
    {
        return truncate_chars(msg.trim(), MAX_ERROR_SNIPPET_CHARS);
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "empty error body".to_string()
    } else {
        truncate_chars(trimmed, MAX_ERROR_SNIPPET_CHARS)
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Message;
    use crate::tools::ToolRegistry;

    #[test]
    fn openai_request_and_response_round_trip_multi_tool_calls() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("sys prompt"),
            Message::user("read two files"),
            Message::assistant_tool_calls(
                Some("Checking both files.".to_string()),
                vec![
                    ToolCall::new("read_file", json!({ "path": "Cargo.toml", "start_line": 1 }))
                        .with_id(Some("call_1".to_string())),
                    ToolCall::new("list_dir", json!({ "max_depth": 2 }))
                        .with_id(Some("call_2".to_string())),
                ],
            ),
            Message::tool_result(Some("call_1".to_string()), "read_file", "cargo content"),
            Message::tool_result(Some("call_2".to_string()), "list_dir", "src/"),
        ];
        let req = ProviderRequest {
            model: "gpt-4o-mini",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_openai_request(&req, 1024);
        assert_eq!(payload["model"], "gpt-4o-mini");
        assert_eq!(payload["messages"][2]["tool_calls"].as_array().map(Vec::len), Some(2));
        assert_eq!(payload["messages"][3]["tool_call_id"], "call_1");
        assert_eq!(payload["messages"][4]["tool_call_id"], "call_2");

        let resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Running two tools.",
                    "tool_calls": [
                        {
                            "id": "call_oai_1",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"Cargo.toml\",\"start_line\":1}"
                            }
                        },
                        {
                            "id": "call_oai_2",
                            "type": "function",
                            "function": {
                                "name": "search_files",
                                "arguments": "{\"query\":\"Agent\"}"
                            }
                        }
                    ]
                }
            }]
        });
        let action = parse_openai_response(&resp).expect("should parse multi tool calls");
        assert_eq!(
            action,
            AgentAction::ToolCalls {
                assistant_text: Some("Running two tools.".to_string()),
                calls: vec![
                    ToolCall::new("read_file", json!({"path": "Cargo.toml", "start_line": 1}))
                        .with_id(Some("call_oai_1".to_string())),
                    ToolCall::new("search_files", json!({"query": "Agent"}))
                        .with_id(Some("call_oai_2".to_string())),
                ],
            }
        );
    }

    #[test]
    fn gemini_request_groups_parallel_calls_and_preserves_thought_signature() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("be helpful"),
            Message::user("inspect workspace"),
            Message::assistant_tool_calls(
                None,
                vec![
                    ToolCall::new("workspace_info", json!({}))
                        .with_thought_signature(Some("sig_1".to_string())),
                    ToolCall::new("echo", json!({ "text": "ping" }))
                        .with_id(Some("fc_2".to_string()))
                        .with_thought_signature(Some("sig_2".to_string())),
                ],
            ),
            Message::tool_result(None, "workspace_info", "entries: 2"),
            Message::tool_result(Some("fc_2".to_string()), "echo", "ping"),
        ];
        let req = ProviderRequest {
            model: "gemini-2.5-flash",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_gemini_request(&req, 2048);
        assert_eq!(payload["systemInstruction"]["parts"][0]["text"], "be helpful");
        assert_eq!(payload["contents"].as_array().map(Vec::len), Some(3));
        assert_eq!(payload["contents"][1]["parts"].as_array().map(Vec::len), Some(2));
        assert_eq!(payload["contents"][1]["parts"][0]["thoughtSignature"], "sig_1");
        assert!(payload["contents"][1]["parts"][0]["functionCall"].get("id").is_none());
        // Both tool responses must be grouped inside a single user turn.
        assert_eq!(payload["contents"][2]["role"], "user");
        assert_eq!(payload["contents"][2]["parts"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            payload["contents"][2]["parts"][1]["functionResponse"]["id"],
            "fc_2"
        );
        assert!(payload["tools"][0]["functionDeclarations"][0].get("parametersJsonSchema").is_some());

        let resp = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [
                        { "thought": true, "text": "internal scratchpad" },
                        {
                            "thoughtSignature": "sig_next",
                            "functionCall": {
                                "id": "fc_1",
                                "name": "echo",
                                "args": { "text": "gemini-ok" }
                            }
                        }
                    ]
                }
            }]
        });
        let action = parse_gemini_response(&resp).expect("should parse functionCall");
        assert_eq!(
            action,
            AgentAction::ToolCalls {
                assistant_text: None,
                calls: vec![
                    ToolCall::new("echo", json!({"text": "gemini-ok"}))
                        .with_id(Some("fc_1".to_string()))
                        .with_thought_signature(Some("sig_next".to_string())),
                ],
            }
        );
    }

    #[test]
    fn anthropic_request_groups_parallel_tool_results_into_single_user_turn() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("claude sys"),
            Message::user("echo twice"),
            Message::assistant_tool_calls(
                Some("Echoing twice.".to_string()),
                vec![
                    ToolCall::new("echo", json!({ "text": "one" }))
                        .with_id(Some("toolu_1".to_string())),
                    ToolCall::new("echo", json!({ "text": "two" }))
                        .with_id(Some("toolu_2".to_string())),
                ],
            ),
            Message::tool_result(Some("toolu_1".to_string()), "echo", "one"),
            Message::tool_result(Some("toolu_2".to_string()), "echo", "two"),
        ];
        let req = ProviderRequest {
            model: "claude-sonnet-4-5",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_anthropic_request(&req, 2048);
        assert_eq!(payload["system"], "claude sys");
        assert_eq!(payload["messages"].as_array().map(Vec::len), Some(3));
        assert_eq!(payload["messages"][1]["content"].as_array().map(Vec::len), Some(3));
        assert_eq!(payload["messages"][2]["role"], "user");
        assert_eq!(payload["messages"][2]["content"].as_array().map(Vec::len), Some(2));
        assert_eq!(payload["messages"][2]["content"][1]["tool_use_id"], "toolu_2");

        let resp = json!({
            "content": [
                { "type": "text", "text": "Let me echo that." },
                { "type": "tool_use", "id": "toolu_a", "name": "echo", "input": { "text": "a" } },
                { "type": "tool_use", "id": "toolu_b", "name": "echo", "input": { "text": "b" } }
            ]
        });
        let action = parse_anthropic_response(&resp).expect("should parse multi tool_use");
        assert_eq!(
            action,
            AgentAction::ToolCalls {
                assistant_text: Some("Let me echo that.".to_string()),
                calls: vec![
                    ToolCall::new("echo", json!({"text": "a"})).with_id(Some("toolu_a".to_string())),
                    ToolCall::new("echo", json!({"text": "b"})).with_id(Some("toolu_b".to_string())),
                ],
            }
        );
    }

    #[test]
    fn remote_provider_requires_key_except_loopback_openai() {
        let mut remote_gemini = AgentConfig {
            protocol: ApiProtocol::Gemini,
            model: "gemini-2.5-flash".to_string(),
            ..AgentConfig::default()
        };
        assert!(matches!(
            HttpLlmProvider::from_config(&remote_gemini),
            Err(AgentError::Config(_))
        ));
        remote_gemini.api_key = Some("secret-key".to_string());
        let provider = HttpLlmProvider::from_config(&remote_gemini).expect("should build");
        assert!(!format!("{provider:?}").contains("secret-key"));
        assert!(provider.endpoint_url("../../v1/files#").is_err());

        let local_ollama = AgentConfig {
            protocol: ApiProtocol::OpenAiCompatible,
            api_base_url: Some("http://127.0.0.1:11434/v1".to_string()),
            model: "qwen3.5:9b".to_string(),
            ..AgentConfig::default()
        };
        assert!(HttpLlmProvider::from_config(&local_ollama).is_ok());
    }
}

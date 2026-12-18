use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use ureq::tls::{TlsConfig, TlsProvider};

use crate::config::{
    AgentConfig, ApiProtocol, is_loopback_url, validate_http_url, validate_model_name,
};
use crate::error::{AgentError, Result};
use crate::provider::{AgentAction, LocalRuleProvider, Provider, ProviderRequest, Role};
use crate::tools::ToolInput;

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const MAX_ERROR_SNIPPET_CHARS: usize = 320;

/// Multi-protocol HTTP LLM provider supporting OpenAI-compatible, Gemini native,
/// and Anthropic native APIs with full tool-calling round trips.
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
                if let Some(tool_name) = &msg.tool_name {
                    call_seq += 1;
                    let call_id = msg
                        .tool_call_id
                        .clone()
                        .unwrap_or_else(|| format!("call_{call_seq}"));
                    last_call_id = call_id.clone();
                    let args_obj = msg
                        .tool_args
                        .as_ref()
                        .map(map_to_json_object)
                        .unwrap_or_else(|| json!({}));
                    messages.push(json!({
                        "role": "assistant",
                        "content": Value::Null,
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": tool_name,
                                "arguments": args_obj.to_string(),
                            }
                        }]
                    }));
                } else {
                    messages.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                }
            }
            Role::Tool => {
                let call_id = msg
                    .tool_call_id
                    .as_deref()
                    .unwrap_or(last_call_id.as_str());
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

    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array)
        && let Some(first_call) = tool_calls.first()
    {
        let call_id = first_call
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let func = first_call.get("function").ok_or_else(|| {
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

        let input = match func.get("arguments") {
            Some(Value::String(raw_json)) => match serde_json::from_str::<Value>(raw_json) {
                Ok(parsed) => ToolInput::from_json_value(&parsed),
                Err(_) => ToolInput::from_raw(raw_json.clone()),
            },
            Some(other) => ToolInput::from_json_value(other),
            None => ToolInput::default(),
        };

        return Ok(AgentAction::CallTool {
            call_id,
            name,
            input,
            thought_signature: None,
        });
    }

    let answer = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };

    if answer.trim().is_empty() {
        return Err(AgentError::Provider(
            "openai response contained neither tool_calls nor text content".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(answer))
}

/// Builds a Gemini native `v1beta` `generateContent` JSON request body using
/// `parametersJsonSchema` and preserving optional `thoughtSignature` & `id` fields.
pub fn build_gemini_request(request: &ProviderRequest<'_>, max_tokens: u32) -> Value {
    let mut system_parts = Vec::new();
    let mut contents = Vec::new();

    for msg in request.messages {
        match msg.role {
            Role::System => {
                system_parts.push(json!({ "text": msg.content }));
            }
            Role::User => {
                contents.push(json!({
                    "role": "user",
                    "parts": [{ "text": msg.content }],
                }));
            }
            Role::Assistant => {
                if let Some(tool_name) = &msg.tool_name {
                    let args_obj = msg
                        .tool_args
                        .as_ref()
                        .map(map_to_json_object)
                        .unwrap_or_else(|| json!({}));
                    let mut fc = Map::new();
                    fc.insert("name".to_string(), json!(tool_name));
                    fc.insert("args".to_string(), args_obj);
                    if let Some(call_id) = &msg.tool_call_id {
                        fc.insert("id".to_string(), json!(call_id));
                    }
                    let mut part = Map::new();
                    part.insert("functionCall".to_string(), Value::Object(fc));
                    if let Some(sig) = &msg.thought_signature {
                        part.insert("thoughtSignature".to_string(), json!(sig));
                    }
                    contents.push(json!({
                        "role": "model",
                        "parts": [Value::Object(part)],
                    }));
                } else {
                    contents.push(json!({
                        "role": "model",
                        "parts": [{ "text": msg.content }],
                    }));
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
                contents.push(json!({
                    "role": "user",
                    "parts": [{ "functionResponse": Value::Object(fr) }],
                }));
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
            let input = fc
                .get("args")
                .map(ToolInput::from_json_value)
                .unwrap_or_default();
            return Ok(AgentAction::CallTool {
                call_id,
                name,
                input,
                thought_signature,
            });
        }
    }

    let text: String = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");

    if text.trim().is_empty() {
        return Err(AgentError::Provider(
            "gemini response contained neither functionCall nor text parts".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(text))
}

/// Builds an Anthropic native `/v1/messages` JSON request body.
pub fn build_anthropic_request(request: &ProviderRequest<'_>, max_tokens: u32) -> Value {
    let mut system_blocks = Vec::new();
    let mut messages = Vec::new();
    let mut call_seq: usize = 0;
    let mut last_call_id = "toolu_1".to_string();

    for msg in request.messages {
        match msg.role {
            Role::System => system_blocks.push(msg.content.as_str()),
            Role::User => messages.push(json!({
                "role": "user",
                "content": msg.content,
            })),
            Role::Assistant => {
                if let Some(tool_name) = &msg.tool_name {
                    call_seq += 1;
                    let call_id = msg
                        .tool_call_id
                        .clone()
                        .unwrap_or_else(|| format!("toolu_{call_seq}"));
                    last_call_id = call_id.clone();
                    let input_obj = msg
                        .tool_args
                        .as_ref()
                        .map(map_to_json_object)
                        .unwrap_or_else(|| json!({}));
                    messages.push(json!({
                        "role": "assistant",
                        "content": [{
                            "type": "tool_use",
                            "id": call_id,
                            "name": tool_name,
                            "input": input_obj,
                        }]
                    }));
                } else {
                    messages.push(json!({
                        "role": "assistant",
                        "content": msg.content,
                    }));
                }
            }
            Role::Tool => {
                let call_id = msg
                    .tool_call_id
                    .as_deref()
                    .unwrap_or(last_call_id.as_str());
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": msg.content,
                    }]
                }));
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

    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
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
            let input = block
                .get("input")
                .map(ToolInput::from_json_value)
                .unwrap_or_default();
            return Ok(AgentAction::CallTool {
                call_id,
                name,
                input,
                thought_signature: None,
            });
        }
    }

    let text: String = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");

    if text.trim().is_empty() {
        return Err(AgentError::Provider(
            "anthropic response contained neither tool_use nor text blocks".to_string(),
        ));
    }

    Ok(AgentAction::FinalAnswer(text))
}

fn map_to_json_object(map: &std::collections::BTreeMap<String, String>) -> Value {
    let mut obj = Map::new();
    for (k, v) in map {
        obj.insert(k.clone(), Value::String(v.clone()));
    }
    Value::Object(obj)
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
    fn openai_request_and_response_round_trip_tool_calls() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("sys prompt"),
            Message::user("read Cargo.toml"),
        ];
        let req = ProviderRequest {
            model: "gpt-4o-mini",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_openai_request(&req, 1024);
        assert_eq!(payload["model"], "gpt-4o-mini");
        assert_eq!(payload["tools"].as_array().map(Vec::len), Some(3));

        let resp = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_oai_1",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": "{\"path\":\"Cargo.toml\"}"
                        }
                    }]
                }
            }]
        });
        let action = parse_openai_response(&resp).expect("should parse tool call");
        assert_eq!(
            action,
            AgentAction::CallTool {
                call_id: Some("call_oai_1".to_string()),
                name: "read_file".to_string(),
                input: ToolInput::from_json_value(&json!({"path": "Cargo.toml"})),
                thought_signature: None,
            }
        );
    }

    #[test]
    fn gemini_request_uses_parameters_json_schema_and_thought_signature() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("be helpful"),
            Message::user("inspect workspace"),
            Message::assistant_tool_call(
                None,
                "workspace_info",
                Default::default(),
                Some("sig_abc123".to_string()),
            ),
            Message::tool_result(None, "workspace_info", "entries: 2"),
        ];
        let req = ProviderRequest {
            model: "gemini-2.5-flash",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_gemini_request(&req, 2048);
        assert_eq!(payload["systemInstruction"]["parts"][0]["text"], "be helpful");
        assert_eq!(
            payload["contents"][1]["parts"][0]["functionCall"]["name"],
            "workspace_info"
        );
        assert!(payload["contents"][1]["parts"][0]["functionCall"].get("id").is_none());
        assert_eq!(
            payload["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_abc123"
        );
        assert_eq!(
            payload["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            "entries: 2"
        );
        assert!(payload["tools"][0]["functionDeclarations"][0].get("parametersJsonSchema").is_some());
        assert!(payload["tools"][0]["functionDeclarations"][0].get("parameters").is_none());

        let resp = json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{
                        "thoughtSignature": "sig_next",
                        "functionCall": {
                            "id": "fc_1",
                            "name": "echo",
                            "args": { "text": "gemini-ok" }
                        }
                    }]
                }
            }]
        });
        let action = parse_gemini_response(&resp).expect("should parse functionCall");
        assert_eq!(
            action,
            AgentAction::CallTool {
                call_id: Some("fc_1".to_string()),
                name: "echo".to_string(),
                input: ToolInput::from_json_value(&json!({"text": "gemini-ok"})),
                thought_signature: Some("sig_next".to_string()),
            }
        );
    }

    #[test]
    fn anthropic_request_and_response_round_trip_tool_use() {
        let tools = ToolRegistry::with_defaults().specs();
        let messages = vec![
            Message::system("claude sys"),
            Message::user("echo hi"),
            Message::assistant_tool_call(
                Some("toolu_1".to_string()),
                "echo",
                [("text".to_string(), "hi".to_string())]
                    .into_iter()
                    .collect(),
                None,
            ),
            Message::tool_result(Some("toolu_1".to_string()), "echo", "hi"),
        ];
        let req = ProviderRequest {
            model: "claude-sonnet-4-5",
            messages: &messages,
            tools: &tools,
        };
        let payload = build_anthropic_request(&req, 2048);
        assert_eq!(payload["system"], "claude sys");
        assert_eq!(payload["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(payload["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(payload["tools"][0]["name"], "echo");

        let resp = json!({
            "content": [
                { "type": "text", "text": "Let me echo that." },
                { "type": "tool_use", "id": "toolu_2", "name": "echo", "input": { "text": "claude-ok" } }
            ]
        });
        let action = parse_anthropic_response(&resp).expect("should parse tool_use");
        assert_eq!(
            action,
            AgentAction::CallTool {
                call_id: Some("toolu_2".to_string()),
                name: "echo".to_string(),
                input: ToolInput::from_json_value(&json!({"text": "claude-ok"})),
                thought_signature: None,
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

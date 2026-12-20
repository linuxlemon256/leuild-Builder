use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{AgentError, Result};
use crate::tools::{ToolInput, ToolSpec};

/// Role associated with a conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Single structured tool invocation requested by a [`Provider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub name: String,
    #[serde(default = "default_empty_object")]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
}

fn default_empty_object() -> Value {
    json!({})
}

impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            call_id: None,
            name: name.into(),
            arguments: normalize_tool_arguments(arguments),
            thought_signature: None,
        }
    }

    pub fn with_id(mut self, call_id: Option<String>) -> Self {
        self.call_id = call_id;
        self
    }

    pub fn with_thought_signature(mut self, sig: Option<String>) -> Self {
        self.thought_signature = sig;
        self
    }

    pub fn to_tool_input(&self) -> ToolInput {
        ToolInput::from_json_value(&self.arguments)
    }
}

pub(crate) fn normalize_tool_arguments(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map),
        Value::Null => json!({}),
        other => json!({ "input": other }),
    }
}

/// Single message in an agent conversation trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_args: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_name: None,
            tool_call_id: None,
            tool_args: None,
            thought_signature: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_name: None,
            tool_call_id: None,
            tool_args: None,
            thought_signature: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_name: None,
            tool_call_id: None,
            tool_args: None,
            thought_signature: None,
            tool_calls: Vec::new(),
        }
    }

    /// Records one or more structured assistant tool calls in a single turn.
    pub fn assistant_tool_calls(assistant_text: Option<String>, calls: Vec<ToolCall>) -> Self {
        let first_name = calls.first().map(|c| c.name.clone());
        let first_id = calls.first().and_then(|c| c.call_id.clone());
        let first_sig = calls.first().and_then(|c| c.thought_signature.clone());
        Self {
            role: Role::Assistant,
            content: assistant_text.unwrap_or_default(),
            tool_name: first_name,
            tool_call_id: first_id,
            tool_args: None,
            thought_signature: first_sig,
            tool_calls: calls,
        }
    }

    /// Records a single structured assistant tool-call turn for multi-protocol LLM serialization.
    pub fn assistant_tool_call(
        call_id: Option<String>,
        tool_name: impl Into<String>,
        args: BTreeMap<String, String>,
        thought_signature: Option<String>,
    ) -> Self {
        let name = tool_name.into();
        let mut obj = Map::new();
        for (k, v) in &args {
            obj.insert(k.clone(), Value::String(v.clone()));
        }
        let call = ToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: Value::Object(obj),
            thought_signature: thought_signature.clone(),
        };
        Self {
            role: Role::Assistant,
            content: String::new(),
            tool_name: Some(name),
            tool_call_id: call_id,
            tool_args: Some(args),
            thought_signature,
            tool_calls: vec![call],
        }
    }

    /// Returns all tool calls attached to this assistant message, handling both
    /// modern `tool_calls` and legacy single-call deserialized payloads.
    pub fn effective_tool_calls(&self) -> Vec<ToolCall> {
        if !self.tool_calls.is_empty() {
            return self.tool_calls.clone();
        }
        if let Some(name) = &self.tool_name
            && self.role == Role::Assistant
        {
            let mut obj = Map::new();
            if let Some(args) = &self.tool_args {
                for (k, v) in args {
                    obj.insert(k.clone(), Value::String(v.clone()));
                }
            }
            return vec![ToolCall {
                call_id: self.tool_call_id.clone(),
                name: name.clone(),
                arguments: Value::Object(obj),
                thought_signature: self.thought_signature.clone(),
            }];
        }
        Vec::new()
    }

    pub fn tool(tool_name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_name: Some(tool_name.into()),
            tool_call_id: None,
            tool_args: None,
            thought_signature: None,
            tool_calls: Vec::new(),
        }
    }

    /// Records a structured tool observation linked to an optional tool-call ID.
    pub fn tool_result(
        call_id: Option<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_name: Some(tool_name.into()),
            tool_call_id: call_id,
            tool_args: None,
            thought_signature: None,
            tool_calls: Vec::new(),
        }
    }
}

/// Next step decided by a [`Provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    ToolCalls {
        assistant_text: Option<String>,
        calls: Vec<ToolCall>,
    },
    FinalAnswer(String),
}

impl AgentAction {
    /// Convenience constructor for a single tool invocation without accompanying text.
    pub fn single_tool_call(call: ToolCall) -> Self {
        Self::ToolCalls {
            assistant_text: None,
            calls: vec![call],
        }
    }
}

/// Read-only context handed to a [`Provider`] on each loop iteration.
#[derive(Debug)]
pub struct ProviderRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
}

/// Abstraction for decision backends (local rules, remote LLM APIs, or mocks).
pub trait Provider {
    fn name(&self) -> &str;
    fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction>;
}

/// Deterministic offline provider for local verification and zero-key scaffolding.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalRuleProvider;

impl Provider for LocalRuleProvider {
    fn name(&self) -> &str {
        "local-rule"
    }

    fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction> {
        let Some((last_user_idx, last_user)) = request
            .messages
            .iter()
            .enumerate()
            .rev()
            .find(|(_, msg)| msg.role == Role::User)
        else {
            return Err(AgentError::Provider(
                "no user message in request".to_string(),
            ));
        };

        if let Some(last_tool) = request.messages[last_user_idx + 1..]
            .iter()
            .rev()
            .find(|msg| msg.role == Role::Tool)
        {
            let tool_label = last_tool.tool_name.as_deref().unwrap_or("tool");
            if last_tool.content.starts_with("[tool error]") {
                return Ok(AgentAction::FinalAnswer(format!(
                    "Tool `{tool_label}` failed:\n{}",
                    last_tool.content
                )));
            }
            return Ok(AgentAction::FinalAnswer(format!(
                "Completed via `{tool_label}`:\n{}",
                last_tool.content
            )));
        }

        let user_task = last_user.content.trim();

        if user_task.eq_ignore_ascii_case("/workspace")
            || user_task.eq_ignore_ascii_case("workspace")
            || user_task.eq_ignore_ascii_case("inspect workspace")
        {
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "workspace_info",
                json!({}),
            )));
        }

        if user_task.eq_ignore_ascii_case("/ls") {
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "list_dir",
                json!({}),
            )));
        }

        if let Some(path) = strip_prefix_ignore_ascii_case(user_task, "/ls ") {
            let trimmed = path.trim();
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "list_dir",
                json!({ "path": trimmed }),
            )));
        }

        if let Some(query) = strip_prefix_ignore_ascii_case(user_task, "/search ") {
            let trimmed = query.trim();
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "search_files",
                json!({ "query": trimmed }),
            )));
        }

        if let Some(path) = strip_prefix_ignore_ascii_case(user_task, "/read ") {
            let trimmed = path.trim();
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "read_file",
                json!({ "path": trimmed }),
            )));
        }

        if let Some(text) = strip_prefix_ignore_ascii_case(user_task, "/echo ") {
            let trimmed = text.trim();
            return Ok(AgentAction::single_tool_call(ToolCall::new(
                "echo",
                json!({ "text": trimmed }),
            )));
        }

        let available: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        Ok(AgentAction::FinalAnswer(format!(
            "[{} / {}] Received task: \"{}\"\nAvailable tools: {}\nOffline directives: `/workspace`, `/ls [path]`, `/search <query>`, `/read <path>`, `/echo <text>`.\nConfigure an OpenAI-compatible, Gemini, or Anthropic API key in Settings for full autonomous tasks.",
            self.name(),
            request.model,
            user_task,
            if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            }
        )))
    }
}

fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = input.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_read_directive_to_read_file_tool() {
        let provider = LocalRuleProvider;
        let messages = vec![Message::user("/READ Cargo.toml")];
        let request = ProviderRequest {
            model: "local-rule-v1",
            messages: &messages,
            tools: &[],
        };

        let action = provider
            .next_action(&request)
            .expect("directive should route");
        assert_eq!(
            action,
            AgentAction::single_tool_call(ToolCall::new(
                "read_file",
                json!({ "path": "Cargo.toml" })
            ))
        );
    }

    #[test]
    fn finalizes_only_on_tool_observation_after_latest_user_turn() {
        let provider = LocalRuleProvider;
        let messages = vec![
            Message::user("/echo first"),
            Message::tool("echo", "first"),
            Message::assistant("Completed via `echo`:\nfirst"),
            Message::user("/echo second"),
        ];
        let request = ProviderRequest {
            model: "local-rule-v1",
            messages: &messages,
            tools: &[],
        };

        let action = provider
            .next_action(&request)
            .expect("new user turn should invoke tool again");
        assert_eq!(
            action,
            AgentAction::single_tool_call(ToolCall::new("echo", json!({ "text": "second" })))
        );
    }
}

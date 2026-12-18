use std::fmt;

use crate::error::{AgentError, Result};
use crate::tools::{ToolInput, ToolSpec};

/// Role associated with a conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Single message in an agent conversation trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_name: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_name: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_name: None,
        }
    }

    pub fn tool(tool_name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_name: Some(tool_name.into()),
        }
    }
}

/// Next step decided by a [`Provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    CallTool { name: String, input: ToolInput },
    FinalAnswer(String),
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

/// Zero-dependency deterministic provider for offline verification and scaffolding.
///
/// Supported starter directives:
/// - `/workspace` (aliases: `workspace`, `inspect workspace`) -> calls `workspace_info`
/// - `/read <relative-path>` -> calls `read_file`
/// - `/echo <text>` -> calls `echo`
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
            return Ok(AgentAction::CallTool {
                name: "workspace_info".to_string(),
                input: ToolInput::default(),
            });
        }

        if let Some(path) = strip_prefix_ignore_ascii_case(user_task, "/read ") {
            let trimmed = path.trim();
            return Ok(AgentAction::CallTool {
                name: "read_file".to_string(),
                input: ToolInput::from_raw(trimmed).with_arg("path", trimmed),
            });
        }

        if let Some(text) = strip_prefix_ignore_ascii_case(user_task, "/echo ") {
            let trimmed = text.trim();
            return Ok(AgentAction::CallTool {
                name: "echo".to_string(),
                input: ToolInput::from_raw(trimmed).with_arg("text", trimmed),
            });
        }

        let available: Vec<&str> = request.tools.iter().map(|t| t.name.as_str()).collect();
        Ok(AgentAction::FinalAnswer(format!(
            "[{} / {}] Received task: \"{}\"\nAvailable tools: {}\nStarter directives: `/workspace`, `/read <relative-path>`, `/echo <text>`.",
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
            AgentAction::CallTool {
                name: "read_file".to_string(),
                input: ToolInput::from_raw("Cargo.toml").with_arg("path", "Cargo.toml"),
            }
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
            AgentAction::CallTool {
                name: "echo".to_string(),
                input: ToolInput::from_raw("second").with_arg("text", "second"),
            }
        );
    }
}

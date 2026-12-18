use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::AgentConfig;
use crate::error::{AgentError, Result};
use crate::provider::{AgentAction, Message, Provider, ProviderRequest};
use crate::tools::{ToolContext, ToolRegistry};

/// Single recorded iteration of the agent loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    pub step: usize,
    pub action: String,
    pub observation: Option<String>,
}

/// Output summary produced by [`Agent::run`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub final_answer: String,
    pub steps: Vec<StepRecord>,
}

/// Core working-agent runner coordinating a [`Provider`] and [`ToolRegistry`].
#[derive(Debug)]
pub struct Agent<P: Provider> {
    config: AgentConfig,
    provider: P,
    tools: ToolRegistry,
}

impl<P: Provider> Agent<P> {
    pub fn new(config: AgentConfig, provider: P, tools: ToolRegistry) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            provider,
            tools,
        })
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn provider(&self) -> &P {
        &self.provider
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// Executes the think -> act -> observe loop until completion or step exhaustion.
    pub fn run(&self, task: &str) -> Result<RunReport> {
        let trimmed_task = task.trim();
        if trimmed_task.is_empty() {
            return Err(AgentError::InvalidInput(
                "task prompt must not be empty".to_string(),
            ));
        }

        let tool_specs = self.tools.specs();
        let ctx = ToolContext {
            workspace_root: self.config.workspace_root.clone(),
        };

        let mut messages = vec![
            Message::system(format!(
                "You are {}, a working agent operating inside workspace {}. Use the provided tools when needed and answer concisely.",
                self.config.agent_name,
                self.config.workspace_root.display()
            )),
            Message::user(trimmed_task),
        ];
        let mut steps = Vec::new();

        for step in 1..=self.config.max_steps {
            let request = ProviderRequest {
                model: &self.config.model,
                messages: &messages,
                tools: &tool_specs,
            };

            match self.provider.next_action(&request)? {
                AgentAction::FinalAnswer(answer) => {
                    steps.push(StepRecord {
                        step,
                        action: "final_answer".to_string(),
                        observation: None,
                    });
                    return Ok(RunReport {
                        final_answer: answer,
                        steps,
                    });
                }
                AgentAction::CallTool {
                    call_id,
                    name,
                    input,
                    thought_signature,
                } => {
                    let mut args: BTreeMap<String, String> = input.args.clone();
                    if args.is_empty() && !input.raw.trim().is_empty() {
                        args.insert("input".to_string(), input.raw.clone());
                    }

                    messages.push(Message::assistant_tool_call(
                        call_id.clone(),
                        name.clone(),
                        args,
                        thought_signature,
                    ));
                    let output = self.tools.execute(&name, &input, &ctx)?;
                    let observation = if output.is_error {
                        format!("[tool error] {}", output.content)
                    } else {
                        output.content
                    };
                    messages.push(Message::tool_result(
                        call_id,
                        name.clone(),
                        observation.clone(),
                    ));
                    steps.push(StepRecord {
                        step,
                        action: format!("call_tool:{name}"),
                        observation: Some(observation),
                    });
                }
            }
        }

        Err(AgentError::MaxStepsExceeded(self.config.max_steps))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::LocalRuleProvider;
    use crate::tools::{Tool, ToolInput, ToolOutput, ToolSpec};
    use serde_json::json;

    struct SoftErrorTool;

    impl Tool for SoftErrorTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "soft_fail".to_string(),
                description: "Returns a recoverable ToolOutput::error".to_string(),
                parameters_schema: json!({"type": "object", "properties": {}}),
            }
        }

        fn execute(&self, _input: &ToolInput, _ctx: &ToolContext) -> Result<ToolOutput> {
            Ok(ToolOutput::error("recoverable problem"))
        }
    }

    struct CallSoftFailProvider;

    impl Provider for CallSoftFailProvider {
        fn name(&self) -> &str {
            "soft-fail-mock"
        }

        fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction> {
            if let Some(obs) = request
                .messages
                .iter()
                .rev()
                .find(|m| m.role == crate::provider::Role::Tool)
            {
                return Ok(AgentAction::FinalAnswer(format!("handled: {}", obs.content)));
            }
            Ok(AgentAction::CallTool {
                call_id: Some("call_soft_1".to_string()),
                name: "soft_fail".to_string(),
                input: ToolInput::default(),
                thought_signature: None,
            })
        }
    }

    #[test]
    fn rejects_blank_task() {
        let agent = Agent::new(
            AgentConfig::default(),
            LocalRuleProvider,
            ToolRegistry::with_defaults(),
        )
        .expect("default agent should construct");

        assert!(matches!(agent.run("   "), Err(AgentError::InvalidInput(_))));
    }

    #[test]
    fn runs_two_step_echo_loop() {
        let agent = Agent::new(
            AgentConfig::default(),
            LocalRuleProvider,
            ToolRegistry::with_defaults(),
        )
        .expect("default agent should construct");

        let report = agent
            .run("/echo rust-ready")
            .expect("echo loop should succeed");
        assert_eq!(report.steps.len(), 2);
        assert_eq!(report.steps[0].action, "call_tool:echo");
        assert_eq!(report.steps[1].action, "final_answer");
        assert!(report.final_answer.contains("rust-ready"));
    }

    #[test]
    fn feeds_recoverable_tool_error_output_back_to_provider() {
        let mut tools = ToolRegistry::new();
        tools.register(SoftErrorTool);
        let agent = Agent::new(AgentConfig::default(), CallSoftFailProvider, tools)
            .expect("agent should construct");

        let report = agent.run("trigger soft fail").expect("should recover");
        assert_eq!(report.steps.len(), 2);
        assert_eq!(
            report.steps[0].observation.as_deref(),
            Some("[tool error] recoverable problem")
        );
        assert_eq!(
            report.final_answer,
            "handled: [tool error] recoverable problem"
        );
    }
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::config::{AgentConfig, PermissionMode};
use crate::error::{AgentError, Result};
use crate::provider::{AgentAction, Message, Provider, ProviderRequest, Role};
use crate::tools::{ToolContext, ToolOutput, ToolRegistry, ToolSafety};

const MAX_OBSERVATION_BYTES: usize = 24 * 1024;
static APPROVAL_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Single recorded iteration of the agent loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    pub step: usize,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub observation: Option<String>,
    #[serde(default)]
    pub is_error: bool,
}

/// Output summary produced by [`Agent::run`] or [`Agent::run_conversation`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub final_answer: String,
    pub steps: Vec<StepRecord>,
}

/// Interactive confirmation request raised before executing a modifying tool or shell command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: u64,
    pub tool_name: String,
    pub safety: ToolSafety,
    pub summary: String,
    pub detail: String,
}

/// User decision returned in response to an [`ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveCategoryForSession,
    Deny(Option<String>),
}

/// Remembers per-chat session-scoped category approvals ("Allow edits/commands this session").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionApprovals {
    pub allow_workspace_writes: bool,
    pub allow_commands: bool,
}

impl SessionApprovals {
    pub fn is_allowed(&self, safety: ToolSafety) -> bool {
        match safety {
            ToolSafety::ReadOnly => true,
            ToolSafety::WorkspaceWrite => self.allow_workspace_writes,
            ToolSafety::CommandExecution => self.allow_commands,
        }
    }

    pub fn grant_category(&mut self, safety: ToolSafety) {
        match safety {
            ToolSafety::ReadOnly => {}
            ToolSafety::WorkspaceWrite => self.allow_workspace_writes = true,
            ToolSafety::CommandExecution => self.allow_commands = true,
        }
    }
}

/// Live progress events emitted by [`Agent::run_conversation`] for streaming UIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    StepStarted {
        step: usize,
        max_steps: usize,
    },
    AssistantNote(String),
    ToolStarted {
        step: usize,
        tool_name: String,
        summary: String,
    },
    ToolFinished {
        step: usize,
        tool_name: String,
        summary: String,
        ok: bool,
        output: String,
    },
}

/// Optional runtime callbacks and cancellation token for [`Agent::run_conversation`].
#[derive(Default)]
pub struct RunHooks<'a> {
    pub cancel: Option<Arc<AtomicBool>>,
    pub on_event: Option<&'a mut dyn FnMut(AgentEvent)>,
    pub on_approval: Option<&'a mut dyn FnMut(ApprovalRequest) -> ApprovalDecision>,
}

impl<'a> RunHooks<'a> {
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn emit(&mut self, event: AgentEvent) {
        if let Some(cb) = self.on_event.as_deref_mut() {
            cb(event);
        }
    }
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

    /// Executes a standalone single-turn task (non-interactive; approval-gated tools are denied).
    pub fn run(&self, task: &str) -> Result<RunReport> {
        let mut history = Vec::new();
        let mut approvals = SessionApprovals::default();
        let mut hooks = RunHooks::default();
        self.run_conversation(&mut history, task, &mut approvals, &mut hooks)
    }

    /// Executes a multi-turn working-agent task against persistent `history`, emitting
    /// live [`AgentEvent`]s, enforcing [`PermissionMode`] + interactive approvals, and
    /// preserving protocol-balanced conversation checkpoints on cancellation.
    pub fn run_conversation(
        &self,
        history: &mut Vec<Message>,
        task: &str,
        session_approvals: &mut SessionApprovals,
        hooks: &mut RunHooks<'_>,
    ) -> Result<RunReport> {
        let trimmed_task = task.trim();
        if trimmed_task.is_empty() {
            return Err(AgentError::InvalidInput(
                "task prompt must not be empty".to_string(),
            ));
        }

        let tool_specs = self.tools.specs();
        let ctx = match hooks.cancel.clone() {
            Some(flag) => ToolContext::with_cancel(self.config.workspace_root.clone(), flag),
            None => ToolContext::new(self.config.workspace_root.clone()),
        };

        let system_prompt = build_system_prompt(&self.config);
        let mut working = history.clone();
        if matches!(working.first().map(|m| m.role), Some(Role::System)) {
            working[0] = Message::system(system_prompt);
        } else {
            working.insert(0, Message::system(system_prompt));
        }
        working.push(Message::user(trimmed_task));

        let mut steps = Vec::new();

        for step in 1..=self.config.max_steps {
            if hooks.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            hooks.emit(AgentEvent::StepStarted {
                step,
                max_steps: self.config.max_steps,
            });

            let request = ProviderRequest {
                model: &self.config.model,
                messages: &working,
                tools: &tool_specs,
            };

            let action = self.provider.next_action(&request)?;
            if hooks.is_cancelled() {
                return Err(AgentError::Cancelled);
            }

            match action {
                AgentAction::FinalAnswer(answer) => {
                    working.push(Message::assistant(&answer));
                    *history = working;
                    steps.push(StepRecord {
                        step,
                        action: "final_answer".to_string(),
                        summary: None,
                        observation: None,
                        is_error: false,
                    });
                    return Ok(RunReport {
                        final_answer: answer,
                        steps,
                    });
                }
                AgentAction::ToolCalls {
                    assistant_text,
                    calls,
                } => {
                    if calls.is_empty() {
                        return Err(AgentError::Provider(
                            "provider emitted an empty tool_calls batch".to_string(),
                        ));
                    }
                    if let Some(note) = assistant_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        hooks.emit(AgentEvent::AssistantNote(note.to_string()));
                    }

                    working.push(Message::assistant_tool_calls(assistant_text, calls.clone()));

                    let mut executed_any = false;
                    for (call_idx, call) in calls.iter().enumerate() {
                        if hooks.is_cancelled() {
                            if executed_any {
                                for skipped in &calls[call_idx..] {
                                    working.push(Message::tool_result(
                                        skipped.call_id.clone(),
                                        skipped.name.clone(),
                                        "[tool error] cancelled by user".to_string(),
                                    ));
                                }
                                *history = working;
                            }
                            return Err(AgentError::Cancelled);
                        }

                        let input = call.to_tool_input();
                        let exec_res = self.execute_single_tool(
                            step,
                            &call.name,
                            &input,
                            &ctx,
                            session_approvals,
                            hooks,
                        );
                        let (summary, output) = match exec_res {
                            Ok(pair) => pair,
                            Err(AgentError::Cancelled) => {
                                if executed_any {
                                    for skipped in &calls[call_idx..] {
                                        working.push(Message::tool_result(
                                            skipped.call_id.clone(),
                                            skipped.name.clone(),
                                            "[tool error] cancelled by user".to_string(),
                                        ));
                                    }
                                    *history = working;
                                }
                                return Err(AgentError::Cancelled);
                            }
                            Err(err) => return Err(err),
                        };

                        executed_any = true;
                        let raw_obs = if output.is_error {
                            format!("[tool error] {}", output.content)
                        } else {
                            output.content
                        };
                        let observation = truncate_observation(&raw_obs);

                        working.push(Message::tool_result(
                            call.call_id.clone(),
                            call.name.clone(),
                            observation.clone(),
                        ));

                        steps.push(StepRecord {
                            step,
                            action: format!("call_tool:{}", call.name),
                            summary: Some(summary.clone()),
                            observation: Some(observation.clone()),
                            is_error: output.is_error,
                        });

                        hooks.emit(AgentEvent::ToolFinished {
                            step,
                            tool_name: call.name.clone(),
                            summary,
                            ok: !output.is_error,
                            output: observation,
                        });
                    }

                    // All tool calls in this assistant batch now have paired tool_result entries.
                    *history = working.clone();
                }
            }
        }

        Err(AgentError::MaxStepsExceeded(self.config.max_steps))
    }

    fn execute_single_tool(
        &self,
        step: usize,
        name: &str,
        input: &crate::tools::ToolInput,
        ctx: &ToolContext,
        session_approvals: &mut SessionApprovals,
        hooks: &mut RunHooks<'_>,
    ) -> Result<(String, ToolOutput)> {
        let Some(tool) = self.tools.get(name) else {
            return Ok((
                name.to_string(),
                ToolOutput::error(format!(
                    "tool '{name}' is not registered; inspect available tools and retry"
                )),
            ));
        };

        let summary = tool.summarize_call(input);
        let safety = tool.safety();

        if let Some(denied_output) = self.authorize_tool(
            name,
            &summary,
            safety,
            tool,
            input,
            ctx,
            session_approvals,
            hooks,
        )? {
            return Ok((summary, denied_output));
        }

        if hooks.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        hooks.emit(AgentEvent::ToolStarted {
            step,
            tool_name: name.to_string(),
            summary: summary.clone(),
        });

        let output = match tool.execute(input, ctx) {
            Ok(out) => out,
            Err(AgentError::Cancelled) => return Err(AgentError::Cancelled),
            Err(err) => ToolOutput::error(err.to_string()),
        };

        Ok((summary, output))
    }
}

impl<P: Provider> Agent<P> {
    fn authorize_tool(
        &self,
        name: &str,
        summary: &str,
        safety: ToolSafety,
        tool: &dyn crate::tools::Tool,
        input: &crate::tools::ToolInput,
        ctx: &ToolContext,
        session_approvals: &mut SessionApprovals,
        hooks: &mut RunHooks<'_>,
    ) -> Result<Option<ToolOutput>> {
        let needs_approval = match (self.config.permission_mode, safety) {
            (_, ToolSafety::ReadOnly) => false,
            (PermissionMode::ReadOnly, ToolSafety::WorkspaceWrite | ToolSafety::CommandExecution) => {
                return Ok(Some(ToolOutput::error(format!(
                    "permission denied: '{name}' requires write/command permission, but current mode is read-only"
                ))));
            }
            (PermissionMode::WorkspaceWrite, ToolSafety::WorkspaceWrite) => false,
            (PermissionMode::WorkspaceWrite, ToolSafety::CommandExecution) => {
                !session_approvals.is_allowed(safety)
            }
            (PermissionMode::Ask, ToolSafety::WorkspaceWrite | ToolSafety::CommandExecution) => {
                !session_approvals.is_allowed(safety)
            }
        };

        if !needs_approval {
            return Ok(None);
        }

        let preview = match tool.preview_approval(input, ctx) {
            Ok(detail) => detail,
            Err(AgentError::Cancelled) => return Err(AgentError::Cancelled),
            Err(err) => return Ok(Some(ToolOutput::error(err.to_string()))),
        };

        let Some(approver) = hooks.on_approval.as_deref_mut() else {
            return Ok(Some(ToolOutput::error(format!(
                "approval required for '{name}' ({}), but interactive confirmation is unavailable in this mode",
                safety.as_str()
            ))));
        };

        let req = ApprovalRequest {
            id: APPROVAL_ID_SEQ.fetch_add(1, Ordering::Relaxed),
            tool_name: name.to_string(),
            safety,
            summary: summary.to_string(),
            detail: preview,
        };

        let decision = approver(req);
        if hooks.is_cancelled() {
            return Err(AgentError::Cancelled);
        }

        match decision {
            ApprovalDecision::ApproveOnce => Ok(None),
            ApprovalDecision::ApproveCategoryForSession => {
                session_approvals.grant_category(safety);
                Ok(None)
            }
            ApprovalDecision::Deny(reason) => {
                let note = reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|r| format!("user denied '{name}': {r}"))
                    .unwrap_or_else(|| format!("user denied '{name}'; do not retry without a different approach"));
                Ok(Some(ToolOutput::error(note)))
            }
        }
    }
}

fn build_system_prompt(config: &AgentConfig) -> String {
    let os_shell = if cfg!(windows) {
        "Windows (PowerShell)"
    } else {
        "Unix (sh)"
    };
    format!(
        "You are {}, a practical software-engineering and working agent running inside workspace `{}` on {}.\n\
Current permission mode: `{}`.\n\
Working guidelines:\n\
- Inspect the workspace with `list_dir`, `search_files`, and `read_file` before making code changes.\n\
- Prefer `edit_file` with exact surrounding context for targeted edits; use `write_file` only for new files or full rewrites.\n\
- Use `run_command` to run checks, builds, or tests to verify your changes when appropriate.\n\
- If a tool returns an error or a user denies an action, adjust your plan and respond transparently.\n\
- Answer concisely and cite concrete files and results.",
        config.agent_name,
        config.workspace_root.display(),
        os_shell,
        config.permission_mode
    )
}

fn truncate_observation(text: &str) -> String {
    if text.len() <= MAX_OBSERVATION_BYTES {
        return text.to_string();
    }
    let mut end = MAX_OBSERVATION_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n... [tool output truncated: {} bytes total]",
        &text[..end],
        text.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{LocalRuleProvider, ToolCall};
    use crate::tools::{Tool, ToolInput, ToolOutput, ToolSpec};
    use serde_json::json;

    struct SoftErrorTool;

    impl Tool for SoftErrorTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "soft_fail".to_string(),
                description: "Returns a recoverable ToolOutput::error".to_string(),
                safety: ToolSafety::ReadOnly,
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
                .find(|m| m.role == Role::Tool)
            {
                return Ok(AgentAction::FinalAnswer(format!("handled: {}", obs.content)));
            }
            Ok(AgentAction::single_tool_call(
                ToolCall::new("soft_fail", json!({})).with_id(Some("call_soft_1".to_string())),
            ))
        }
    }

    struct WriteTwiceProvider;

    impl Provider for WriteTwiceProvider {
        fn name(&self) -> &str {
            "write-twice-mock"
        }

        fn next_action(&self, request: &ProviderRequest<'_>) -> Result<AgentAction> {
            let tool_count = request
                .messages
                .iter()
                .filter(|m| m.role == Role::Tool)
                .count();
            match tool_count {
                0 => Ok(AgentAction::single_tool_call(
                    ToolCall::new(
                        "write_file",
                        json!({ "path": "a.txt", "content": "first\n" }),
                    )
                    .with_id(Some("w1".to_string())),
                )),
                1 => Ok(AgentAction::single_tool_call(
                    ToolCall::new(
                        "write_file",
                        json!({ "path": "b.txt", "content": "second\n" }),
                    )
                    .with_id(Some("w2".to_string())),
                )),
                _ => Ok(AgentAction::FinalAnswer("done writing".to_string())),
            }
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

    #[test]
    fn ask_mode_requests_approval_and_remembers_session_category_grant() {
        let ws = std::env::temp_dir().join(format!(
            "leuild-agent-approve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();

        let cfg = AgentConfig {
            workspace_root: ws.clone(),
            permission_mode: PermissionMode::Ask,
            ..AgentConfig::default()
        };
        let agent = Agent::new(cfg, WriteTwiceProvider, ToolRegistry::with_defaults()).unwrap();

        let mut history = Vec::new();
        let mut session_approvals = SessionApprovals::default();
        let mut prompts_seen = 0usize;
        let mut approver = |req: ApprovalRequest| {
            prompts_seen += 1;
            assert_eq!(req.tool_name, "write_file");
            assert!(req.detail.contains("+first"));
            ApprovalDecision::ApproveCategoryForSession
        };
        let mut hooks = RunHooks {
            on_approval: Some(&mut approver),
            ..RunHooks::default()
        };

        let report = agent
            .run_conversation(&mut history, "create two files", &mut session_approvals, &mut hooks)
            .expect("conversation should finish");
        assert_eq!(report.final_answer, "done writing");
        assert_eq!(prompts_seen, 1, "second write should reuse session grant");
        assert!(session_approvals.allow_workspace_writes);
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(ws.join("b.txt")).unwrap(), "second\n");

        let _ = std::fs::remove_dir_all(&ws);
    }
}

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{AgentError, Result};

const MAX_WORKSPACE_ENTRIES: usize = 50;
/// Maximum number of bytes read by [`ReadFileTool`].
pub const MAX_READ_BYTES: u64 = 64 * 1024;

/// Static metadata describing a registered tool, including its JSON Schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
}

/// Structured and raw input passed to a tool invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInput {
    pub raw: String,
    pub args: BTreeMap<String, String>,
}

impl ToolInput {
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self {
            raw: raw.into(),
            args: BTreeMap::new(),
        }
    }

    /// Converts a JSON value (typically an object returned by an LLM tool call) into [`ToolInput`].
    pub fn from_json_value(value: &Value) -> Self {
        let mut input = Self::default();
        match value {
            Value::Object(map) => {
                input.raw = value.to_string();
                for (k, v) in map {
                    let rendered = match v {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    input.args.insert(k.clone(), rendered);
                }
            }
            Value::String(s) => {
                input.raw = s.clone();
            }
            Value::Null => {}
            other => {
                input.raw = other.to_string();
            }
        }
        input
    }

    pub fn with_arg(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.args.insert(key.into(), value.into());
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.args.get(key).map(String::as_str)
    }
}

/// Result payload returned by a tool to the agent loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
        }
    }
}

/// Execution context shared with tools.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
}

/// Contract implemented by every agent tool.
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput>;
}

/// Registry storing available tools in deterministic alphabetical order.
#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Box<dyn Tool>>,
}

impl fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.tools.keys().map(String::as_str).collect();
        f.debug_struct("ToolRegistry")
            .field("tools", &names)
            .finish()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    /// Creates a registry populated with the safe, read-only starter tools.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        registry.register(EchoTool);
        registry.register(WorkspaceInfoTool);
        registry.register(ReadFileTool);
        registry
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        let name = tool.spec().name;
        self.tools.insert(name, Box::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.get(name).map(Box::as_ref)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn execute(&self, name: &str, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let tool = self
            .get(name)
            .ok_or_else(|| AgentError::ToolNotFound(name.to_string()))?;
        tool.execute(input, ctx)
    }
}

/// Simple deterministic echo tool for verifying tool routing.
pub struct EchoTool;

impl Tool for EchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "echo".to_string(),
            description: "Echo back provided text for pipeline verification".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Text to echo back"
                    }
                },
                "required": ["text"]
            }),
        }
    }

    fn execute(&self, input: &ToolInput, _ctx: &ToolContext) -> Result<ToolOutput> {
        let text = input
            .get("text")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| input.raw.trim());

        if text.is_empty() {
            return Err(AgentError::ToolExecution {
                tool: "echo".to_string(),
                message: "input text must not be empty".to_string(),
            });
        }

        Ok(ToolOutput::ok(text))
    }
}

/// Read-only tool that inspects top-level entries inside `workspace_root`.
pub struct WorkspaceInfoTool;

impl Tool for WorkspaceInfoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "workspace_info".to_string(),
            description: "Inspect top-level files and directories in the workspace".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn execute(&self, _input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        if !ctx.workspace_root.exists() {
            return Err(AgentError::ToolExecution {
                tool: "workspace_info".to_string(),
                message: format!(
                    "workspace path does not exist: {}",
                    ctx.workspace_root.display()
                ),
            });
        }

        if !ctx.workspace_root.is_dir() {
            return Err(AgentError::ToolExecution {
                tool: "workspace_info".to_string(),
                message: format!(
                    "workspace path is not a directory: {}",
                    ctx.workspace_root.display()
                ),
            });
        }

        let read_dir = fs::read_dir(&ctx.workspace_root).map_err(|err| AgentError::ToolExecution {
            tool: "workspace_info".to_string(),
            message: format!("failed to list workspace directory: {err}"),
        })?;

        let mut entries = Vec::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|err| AgentError::ToolExecution {
                tool: "workspace_info".to_string(),
                message: format!("failed to read workspace entry: {err}"),
            })?;
            let file_type = entry.file_type().map_err(|err| AgentError::ToolExecution {
                tool: "workspace_info".to_string(),
                message: format!("failed to inspect workspace entry type: {err}"),
            })?;
            let kind = if file_type.is_dir() {
                "dir"
            } else if file_type.is_file() {
                "file"
            } else {
                "other"
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push((name, kind));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let total = entries.len();
        let mut lines = Vec::with_capacity(total.min(MAX_WORKSPACE_ENTRIES) + 2);
        lines.push(format!("entries: {total}"));
        for (name, kind) in entries.iter().take(MAX_WORKSPACE_ENTRIES) {
            lines.push(format!("- [{kind}] {name}"));
        }
        if total > MAX_WORKSPACE_ENTRIES {
            lines.push(format!(
                "... truncated ({} additional entries omitted)",
                total - MAX_WORKSPACE_ENTRIES
            ));
        }

        Ok(ToolOutput::ok(lines.join("\n")))
    }
}

/// Read-only tool that safely reads a UTF-8 file strictly inside `workspace_root`.
pub struct ReadFileTool;

impl Tool for ReadFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".to_string(),
            description: "Read a UTF-8 text file located within the workspace root".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative UTF-8 file path inside workspace_root"
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = input
            .get("path")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| input.raw.trim());

        if raw_path.is_empty() {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: "file path must not be empty".to_string(),
            });
        }

        let candidate = resolve_confined_path(&ctx.workspace_root, Path::new(raw_path))?;
        let file = File::open(&candidate).map_err(|err| AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!("failed to open '{raw_path}': {err}"),
        })?;
        let metadata = file.metadata().map_err(|err| AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!("failed to inspect '{raw_path}': {err}"),
        })?;

        if !metadata.is_file() {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("path is not a regular file: {raw_path}"),
            });
        }

        if metadata.len() > MAX_READ_BYTES {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!(
                    "file exceeds {MAX_READ_BYTES} byte read limit ({} bytes)",
                    metadata.len()
                ),
            });
        }

        let mut bytes = Vec::with_capacity((metadata.len() as usize).min(MAX_READ_BYTES as usize));
        file.take(MAX_READ_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("failed to read '{raw_path}': {err}"),
            })?;

        if bytes.len() as u64 > MAX_READ_BYTES {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("file exceeds {MAX_READ_BYTES} byte read limit"),
            });
        }

        let content = String::from_utf8(bytes).map_err(|err| AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!("file '{raw_path}' is not valid UTF-8: {err}"),
        })?;

        Ok(ToolOutput::ok(content))
    }
}

fn resolve_confined_path(workspace_root: &Path, requested: &Path) -> Result<PathBuf> {
    // Lexically validate that the requested path stays strictly relative and
    // within the workspace before touching the filesystem, preventing
    // drive-relative path quirks and out-of-workspace existence probing.
    let mut depth: usize = 0;
    for component in requested.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(AgentError::ToolExecution {
                    tool: "read_file".to_string(),
                    message: format!(
                        "path escapes workspace root and is denied: {}",
                        requested.display()
                    ),
                });
            }
            Component::CurDir => {}
            Component::Normal(_) => {
                depth += 1;
            }
            Component::ParentDir => {
                if depth == 0 {
                    return Err(AgentError::ToolExecution {
                        tool: "read_file".to_string(),
                        message: format!(
                            "path escapes workspace root and is denied: {}",
                            requested.display()
                        ),
                    });
                }
                depth -= 1;
            }
        }
    }

    let canonical_root =
        fs::canonicalize(workspace_root).map_err(|err| AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!("failed to resolve workspace root: {err}"),
        })?;

    if !canonical_root.is_dir() {
        return Err(AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!(
                "workspace path is not a directory: {}",
                workspace_root.display()
            ),
        });
    }

    let joined = canonical_root.join(requested);
    let canonical_target = fs::canonicalize(&joined).map_err(|err| AgentError::ToolExecution {
        tool: "read_file".to_string(),
        message: format!("failed to resolve '{}': {err}", requested.display()),
    })?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!(
                "path escapes workspace root and is denied: {}",
                requested.display()
            ),
        });
    }

    Ok(canonical_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_contains_expected_tools_and_schemas() {
        let registry = ToolRegistry::with_defaults();
        let specs = registry.specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["echo", "read_file", "workspace_info"]);
        assert_eq!(specs[1].parameters_schema["required"][0], "path");
        assert!(format!("{registry:?}").contains("read_file"));
    }

    #[test]
    fn echo_tool_validates_non_empty_input_and_json_conversion() {
        let registry = ToolRegistry::with_defaults();
        let ctx = ToolContext {
            workspace_root: PathBuf::from("."),
        };

        let input = ToolInput::from_json_value(&json!({"text": "hello json"}));
        let ok = registry
            .execute("echo", &input, &ctx)
            .expect("echo should succeed");
        assert_eq!(ok.content, "hello json");

        let err = registry.execute("echo", &ToolInput::from_raw("   "), &ctx);
        assert!(matches!(err, Err(AgentError::ToolExecution { .. })));
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{AgentError, Result};

const MAX_WORKSPACE_ENTRIES: usize = 50;
/// Maximum number of bytes read by [`ReadFileTool`] in whole-file mode.
pub const MAX_READ_BYTES: u64 = 64 * 1024;
/// Maximum file size scanned by line-ranged `read_file` or `edit_file`.
const MAX_SLICED_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum lines returned in one line-ranged `read_file` call.
const MAX_READ_LINES: usize = 400;
/// Maximum bytes written by `write_file`.
const MAX_WRITE_BYTES: usize = 512 * 1024;
/// Maximum entries listed by `list_dir`.
const MAX_LIST_ENTRIES: usize = 200;
/// Maximum bytes scanned per file during `search_files`.
const MAX_SEARCH_FILE_BYTES: u64 = 512 * 1024;
/// Maximum files visited during `search_files`.
const MAX_SEARCH_FILES_VISITED: usize = 2000;
/// Maximum recursion depth for `search_files` to guard against deep or cyclic trees.
const MAX_SEARCH_DEPTH: usize = 32;
/// Maximum directories visited during `search_files` or `list_dir`.
const MAX_DIRS_VISITED: usize = 5000;
/// Maximum time waited to drain child stdout/stderr pipes after process exit/kill.
const READER_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum command output bytes captured per stream (`stdout` / `stderr`).
const MAX_CMD_STREAM_BYTES: usize = 64 * 1024;
/// Default command timeout in seconds.
const DEFAULT_CMD_TIMEOUT_SECS: u64 = 30;
/// Maximum command timeout in seconds.
const MAX_CMD_TIMEOUT_SECS: u64 = 120;
/// Maximum diff preview lines rendered in approval/tool output.
const MAX_DIFF_LINES: usize = 80;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const IGNORED_DIRS: [&str; 8] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    ".next",
];

/// Risk classification for a tool, used by the permission and approval gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolSafety {
    #[default]
    ReadOnly,
    WorkspaceWrite,
    CommandExecution,
}

impl ToolSafety {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::CommandExecution => "command",
        }
    }
}

/// Static metadata describing a registered tool, including its JSON Schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub safety: ToolSafety,
    pub parameters_schema: Value,
}

/// Structured and raw input passed to a tool invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInput {
    pub raw: String,
    pub args: BTreeMap<String, String>,
    #[serde(default)]
    pub json: Value,
}

impl ToolInput {
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self {
            raw: raw.into(),
            args: BTreeMap::new(),
            json: Value::Null,
        }
    }

    /// Converts a JSON value (typically an object returned by an LLM tool call) into [`ToolInput`].
    pub fn from_json_value(value: &Value) -> Self {
        let mut input = Self {
            raw: String::new(),
            args: BTreeMap::new(),
            json: value.clone(),
        };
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
        let k = key.into();
        let v = value.into();
        self.args.insert(k.clone(), v.clone());
        if let Value::Object(ref mut map) = self.json {
            map.insert(k, Value::String(v));
        } else {
            self.json = json!({ k: v });
        }
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.args.get(key).map(String::as_str)
    }

    pub fn get_usize(&self, key: &str) -> Option<usize> {
        if let Some(n) = self.json.get(key).and_then(Value::as_u64) {
            return usize::try_from(n).ok();
        }
        self.get(key).and_then(|s| s.trim().parse::<usize>().ok())
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        if let Some(n) = self.json.get(key).and_then(Value::as_u64) {
            return Some(n);
        }
        self.get(key).and_then(|s| s.trim().parse::<u64>().ok())
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        if let Some(b) = self.json.get(key).and_then(Value::as_bool) {
            return Some(b);
        }
        self.get(key).and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        })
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

/// Execution context passed into every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl ToolContext {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            cancel: None,
        }
    }

    pub fn with_cancel(workspace_root: impl Into<PathBuf>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            cancel: Some(cancel),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

/// Contract implemented by all agent tools.
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput>;

    fn safety(&self) -> ToolSafety {
        self.spec().safety
    }

    /// Short human-readable one-line summary of the requested call (for UI cards & logs).
    fn summarize_call(&self, input: &ToolInput) -> String {
        let name = self.spec().name;
        if let Some(path) = input.get("path").map(str::trim).filter(|s| !s.is_empty()) {
            return format!("{name} {path}");
        }
        if let Some(query) = input.get("query").map(str::trim).filter(|s| !s.is_empty()) {
            return format!("{name} \"{query}\"");
        }
        if let Some(cmd) = input.get("command").map(str::trim).filter(|s| !s.is_empty()) {
            let first = cmd.lines().next().unwrap_or(cmd);
            return format!("{name}: {}", truncate_str(first, 72));
        }
        name
    }

    /// Builds a detailed preview (unified diff or shell command) shown inside the approval card.
    fn preview_approval(&self, input: &ToolInput, _ctx: &ToolContext) -> Result<String> {
        Ok(format!(
            "Tool: {}\nArguments: {}",
            self.spec().name,
            if input.raw.trim().is_empty() {
                "{}"
            } else {
                input.raw.trim()
            }
        ))
    }
}

/// Deterministic registry storing available tools by name.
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

    /// Creates a registry populated with the full working-agent toolbelt.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        registry.register(EchoTool);
        registry.register(WorkspaceInfoTool);
        registry.register(ListDirTool);
        registry.register(SearchFilesTool);
        registry.register(ReadFileTool);
        registry.register(WriteFileTool);
        registry.register(EditFileTool);
        registry.register(RunCommandTool);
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
            safety: ToolSafety::ReadOnly,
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
            safety: ToolSafety::ReadOnly,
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

/// Read-only recursive directory lister skipping heavy build/VCS folders by default.
pub struct ListDirTool;

impl Tool for ListDirTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir".to_string(),
            description: "Recursively list files and directories inside the workspace (skips .git, target, node_modules by default)".to_string(),
            safety: ToolSafety::ReadOnly,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional relative subdirectory inside workspace_root (default '.')"
                    },
                    "max_depth": {
                        "type": "integer",
                        "description": "Maximum recursion depth from 1 to 6 (default 3)"
                    },
                    "include_hidden": {
                        "type": "boolean",
                        "description": "Include dotfiles and ignored build directories (default false)"
                    }
                }
            }),
        }
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let rel = input
            .get("path")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let max_depth = input.get_usize("max_depth").unwrap_or(3).clamp(1, 6);
        let include_hidden = input.get_bool("include_hidden").unwrap_or(false);

        let (canonical_root, start_dir) =
            resolve_existing_confined_path("list_dir", &ctx.workspace_root, Path::new(rel))?;
        if !start_dir.is_dir() {
            return Err(AgentError::ToolExecution {
                tool: "list_dir".to_string(),
                message: format!("path is not a directory: {rel}"),
            });
        }

        let mut lines = Vec::new();
        let mut truncated = false;
        let mut visited_dirs = BTreeSet::new();
        visited_dirs.insert(start_dir.clone());
        collect_dir_tree(
            &canonical_root,
            &start_dir,
            0,
            max_depth,
            include_hidden,
            &mut visited_dirs,
            &mut lines,
            &mut truncated,
            ctx,
        )?;

        if lines.is_empty() {
            return Ok(ToolOutput::ok(format!("{rel}: (empty directory)")));
        }

        let mut output = format!("path: {rel} (depth <= {max_depth})\n{}", lines.join("\n"));
        if truncated {
            output.push_str(&format!(
                "\n... truncated at {MAX_LIST_ENTRIES} entries; narrow `path` or reduce `max_depth`"
            ));
        }
        Ok(ToolOutput::ok(output))
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_dir_tree(
    canonical_root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    include_hidden: bool,
    visited_dirs: &mut BTreeSet<PathBuf>,
    out: &mut Vec<String>,
    truncated: &mut bool,
    ctx: &ToolContext,
) -> Result<()> {
    if ctx.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    if depth >= max_depth || *truncated || visited_dirs.len() >= MAX_DIRS_VISITED {
        return Ok(());
    }

    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };

    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !include_hidden && (name.starts_with('.') || is_ignored_dir_name(&name)) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let Ok(target) = fs::canonicalize(&path) else {
                continue;
            };
            if !target.starts_with(canonical_root) {
                continue;
            }
        }
        let is_dir = path.is_dir();
        entries.push((name, path, is_dir));
    }

    entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let indent = "  ".repeat(depth);
    for (name, path, is_dir) in entries {
        if out.len() >= MAX_LIST_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        if is_dir {
            out.push(format!("{indent}{name}/"));
            if let Ok(canon) = fs::canonicalize(&path)
                && canon.starts_with(canonical_root)
                && visited_dirs.insert(canon.clone())
            {
                collect_dir_tree(
                    canonical_root,
                    &canon,
                    depth + 1,
                    max_depth,
                    include_hidden,
                    visited_dirs,
                    out,
                    truncated,
                    ctx,
                )?;
            }
        } else {
            out.push(format!("{indent}{name}"));
        }
    }

    Ok(())
}

/// Read-only workspace text search returning `path:line:text` matches.
pub struct SearchFilesTool;

impl Tool for SearchFilesTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_files".to_string(),
            description: "Search for text across workspace source files, returning matching file paths and line numbers".to_string(),
            safety: ToolSafety::ReadOnly,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Substring to search for"
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional relative subdirectory or file inside workspace_root (default '.')"
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether matching is case-sensitive (default false)"
                    },
                    "file_ext": {
                        "type": "string",
                        "description": "Optional file extension filter without leading dot (e.g. 'rs', 'toml')"
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "Maximum matching lines to return (1..=200, default 50)"
                    }
                },
                "required": ["query"]
            }),
        }
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = input
            .get("query")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| input.raw.trim());
        if query.is_empty() {
            return Err(AgentError::ToolExecution {
                tool: "search_files".to_string(),
                message: "query must not be empty".to_string(),
            });
        }

        let rel = input
            .get("path")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let case_sensitive = input.get_bool("case_sensitive").unwrap_or(false);
        let max_results = input.get_usize("max_results").unwrap_or(50).clamp(1, 200);
        let ext_filter = input
            .get("file_ext")
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty());

        let (canonical_root, start_path) =
            resolve_existing_confined_path("search_files", &ctx.workspace_root, Path::new(rel))?;

        let needle = if case_sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };

        let mut matches = Vec::new();
        let mut files_visited = 0usize;
        let mut hit_limit = false;
        let mut visited_dirs = BTreeSet::new();
        if start_path.is_dir() {
            visited_dirs.insert(start_path.clone());
        }

        search_recursive(
            &canonical_root,
            &start_path,
            0,
            &needle,
            case_sensitive,
            ext_filter.as_deref(),
            max_results,
            &mut visited_dirs,
            &mut files_visited,
            &mut matches,
            &mut hit_limit,
            ctx,
        )?;

        if matches.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "No matches for \"{query}\" under '{rel}' (scanned {files_visited} files)."
            )));
        }

        let mut out = format!(
            "matches: {} (scanned {} files)\n{}",
            matches.len(),
            files_visited,
            matches.join("\n")
        );
        if hit_limit {
            out.push_str(&format!(
                "\n... reached limit ({max_results} matches); narrow `path` or refine `query`"
            ));
        }
        Ok(ToolOutput::ok(out))
    }
}

#[allow(clippy::too_many_arguments)]
fn search_recursive(
    canonical_root: &Path,
    path: &Path,
    depth: usize,
    needle: &str,
    case_sensitive: bool,
    ext_filter: Option<&str>,
    max_results: usize,
    visited_dirs: &mut BTreeSet<PathBuf>,
    files_visited: &mut usize,
    matches: &mut Vec<String>,
    hit_limit: &mut bool,
    ctx: &ToolContext,
) -> Result<()> {
    if ctx.is_cancelled() {
        return Err(AgentError::Cancelled);
    }
    if *hit_limit
        || depth > MAX_SEARCH_DEPTH
        || *files_visited >= MAX_SEARCH_FILES_VISITED
        || visited_dirs.len() >= MAX_DIRS_VISITED
    {
        return Ok(());
    }

    if path.is_file() {
        let Ok(canon_file) = fs::canonicalize(path) else {
            return Ok(());
        };
        if !canon_file.starts_with(canonical_root) {
            return Ok(());
        }
        if let Some(ext) = ext_filter {
            let file_ext = canon_file
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if file_ext.as_deref() != Some(ext) {
                return Ok(());
            }
        }
        let Ok(mut file) = File::open(&canon_file) else {
            return Ok(());
        };
        let Ok(meta) = file.metadata() else {
            return Ok(());
        };
        if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
            return Ok(());
        }
        *files_visited += 1;
        let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_SEARCH_FILE_BYTES as usize));
        if file
            .by_ref()
            .take(MAX_SEARCH_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .is_err()
        {
            return Ok(());
        }
        if buf.len() as u64 > MAX_SEARCH_FILE_BYTES || buf.contains(&0) {
            return Ok(());
        }
        let Ok(text) = String::from_utf8(buf) else {
            return Ok(());
        };

        let rel_display = canon_file
            .strip_prefix(canonical_root)
            .unwrap_or(&canon_file)
            .to_string_lossy()
            .replace('\\', "/");

        for (idx, line) in text.lines().enumerate() {
            let found = if case_sensitive {
                line.contains(needle)
            } else {
                line.to_lowercase().contains(needle)
            };
            if found {
                matches.push(format!(
                    "{rel_display}:{}: {}",
                    idx + 1,
                    truncate_str(line.trim(), 180)
                ));
                if matches.len() >= max_results {
                    *hit_limit = true;
                    return Ok(());
                }
            }
        }
        return Ok(());
    }

    let Ok(read_dir) = fs::read_dir(path) else {
        return Ok(());
    };
    let mut children: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry_res in read_dir {
        let Ok(entry) = entry_res else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ignored_dir_name(&name) {
            continue;
        }
        let child_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&child_path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let Ok(target) = fs::canonicalize(&child_path) else {
                continue;
            };
            if !target.starts_with(canonical_root) {
                continue;
            }
            let is_dir = target.is_dir();
            children.push((name, target, is_dir));
        } else {
            let is_dir = meta.is_dir();
            children.push((name, child_path, is_dir));
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, child_path, is_dir) in children {
        if *hit_limit
            || *files_visited >= MAX_SEARCH_FILES_VISITED
            || visited_dirs.len() >= MAX_DIRS_VISITED
        {
            return Ok(());
        }
        if is_dir {
            if let Ok(canon) = fs::canonicalize(&child_path)
                && canon.starts_with(canonical_root)
                && visited_dirs.insert(canon.clone())
            {
                search_recursive(
                    canonical_root,
                    &canon,
                    depth + 1,
                    needle,
                    case_sensitive,
                    ext_filter,
                    max_results,
                    visited_dirs,
                    files_visited,
                    matches,
                    hit_limit,
                    ctx,
                )?;
            }
        } else {
            search_recursive(
                canonical_root,
                &child_path,
                depth + 1,
                needle,
                case_sensitive,
                ext_filter,
                max_results,
                visited_dirs,
                files_visited,
                matches,
                hit_limit,
                ctx,
            )?;
        }
    }

    Ok(())
}

/// Read-only tool that safely reads a UTF-8 file strictly inside `workspace_root`,
/// with optional 1-based line slicing for inspecting large files.
pub struct ReadFileTool;

impl Tool for ReadFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".to_string(),
            description: "Read a UTF-8 text file located within the workspace root, optionally selecting a 1-based start_line/end_line range".to_string(),
            safety: ToolSafety::ReadOnly,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative UTF-8 file path inside workspace_root"
                    },
                    "start_line": {
                        "type": "integer",
                        "description": "Optional 1-based start line (inclusive)"
                    },
                    "end_line": {
                        "type": "integer",
                        "description": "Optional 1-based end line (inclusive)"
                    }
                },
                "required": ["path"]
            }),
        }
    }

    fn summarize_call(&self, input: &ToolInput) -> String {
        let path = input
            .get("path")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(input.raw.trim());
        match (input.get_usize("start_line"), input.get_usize("end_line")) {
            (Some(s), Some(e)) => format!("read_file {path} (L{s}-L{e})"),
            (Some(s), None) => format!("read_file {path} (from L{s})"),
            (None, Some(e)) => format!("read_file {path} (L1-L{e})"),
            (None, None) => format!("read_file {path}"),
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

        let start_line = input.get_usize("start_line");
        let end_line = input.get_usize("end_line");
        let sliced = start_line.is_some() || end_line.is_some();
        let byte_limit = if sliced {
            MAX_SLICED_FILE_BYTES
        } else {
            MAX_READ_BYTES
        };

        let (_, candidate) =
            resolve_existing_confined_path("read_file", &ctx.workspace_root, Path::new(raw_path))?;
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

        if metadata.len() > byte_limit {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!(
                    "file exceeds {byte_limit} byte read limit ({} bytes); specify start_line and end_line to read a range",
                    metadata.len()
                ),
            });
        }

        let mut bytes = Vec::with_capacity((metadata.len() as usize).min(byte_limit as usize));
        file.take(byte_limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("failed to read '{raw_path}': {err}"),
            })?;

        if bytes.len() as u64 > byte_limit {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("file exceeds {byte_limit} byte read limit"),
            });
        }

        let content = String::from_utf8(bytes).map_err(|err| AgentError::ToolExecution {
            tool: "read_file".to_string(),
            message: format!("file '{raw_path}' is not valid UTF-8: {err}"),
        })?;

        if !sliced {
            return Ok(ToolOutput::ok(content));
        }

        let all_lines: Vec<&str> = content.lines().collect();
        let total_lines = all_lines.len();
        if total_lines == 0 {
            return Ok(ToolOutput::ok(format!("{raw_path} (empty file)")));
        }

        let start = start_line.unwrap_or(1).max(1);
        if start > total_lines {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!(
                    "start_line {start} exceeds file length ({total_lines} lines) in '{raw_path}'"
                ),
            });
        }

        let requested_end = end_line
            .unwrap_or_else(|| start.saturating_add(MAX_READ_LINES - 1))
            .min(total_lines);
        if requested_end < start {
            return Err(AgentError::ToolExecution {
                tool: "read_file".to_string(),
                message: format!("end_line ({requested_end}) is smaller than start_line ({start})"),
            });
        }

        let capped_end = requested_end.min(start.saturating_add(MAX_READ_LINES - 1));
        let mut out = format!("{raw_path} (lines {start}-{capped_end} of {total_lines}):\n");
        let mut used_bytes = out.len();
        for (idx, line) in all_lines[start - 1..capped_end].iter().enumerate() {
            let formatted = format!("{}: {}\n", start + idx, line);
            if used_bytes + formatted.len() > MAX_READ_BYTES as usize {
                out.push_str("... truncated at 64 KiB output limit\n");
                break;
            }
            out.push_str(&formatted);
            used_bytes += formatted.len();
        }
        if capped_end < requested_end {
            out.push_str(&format!(
                "... capped at {MAX_READ_LINES} lines per call; request next range starting at line {}\n",
                capped_end + 1
            ));
        }

        Ok(ToolOutput::ok(out.trim_end_matches('\n').to_string()))
    }
}

/// Workspace-confined file writer creating or overwriting UTF-8 text files.
pub struct WriteFileTool;

impl Tool for WriteFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".to_string(),
            description: "Create or overwrite a UTF-8 text file inside the workspace root (prefer edit_file for small targeted edits)".to_string(),
            safety: ToolSafety::WorkspaceWrite,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative file path inside workspace_root"
                    },
                    "content": {
                        "type": "string",
                        "description": "Full UTF-8 file contents to write"
                    },
                    "create_dirs": {
                        "type": "boolean",
                        "description": "Create missing parent directories automatically (default true)"
                    }
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn preview_approval(&self, input: &ToolInput, ctx: &ToolContext) -> Result<String> {
        let raw_path = extract_required_path("write_file", input)?;
        let content = input.get("content").unwrap_or("");
        if content.len() > MAX_WRITE_BYTES {
            return Err(AgentError::ToolExecution {
                tool: "write_file".to_string(),
                message: format!("content exceeds {MAX_WRITE_BYTES} byte write limit"),
            });
        }
        let (_, target) =
            resolve_writable_confined_path("write_file", &ctx.workspace_root, Path::new(raw_path))?;

        let existing = if target.exists() {
            fs::read_to_string(&target).ok()
        } else {
            None
        };

        let header = if existing.is_some() {
            format!("Overwrite file: {raw_path} ({} bytes)\n", content.len())
        } else {
            format!("Create new file: {raw_path} ({} bytes)\n", content.len())
        };
        let diff = build_unified_diff(raw_path, existing.as_deref().unwrap_or(""), content);
        Ok(format!("{header}{diff}"))
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = extract_required_path("write_file", input)?;
        let content = input.get("content").ok_or_else(|| AgentError::ToolExecution {
            tool: "write_file".to_string(),
            message: "missing required `content` field".to_string(),
        })?;
        if content.len() > MAX_WRITE_BYTES {
            return Err(AgentError::ToolExecution {
                tool: "write_file".to_string(),
                message: format!(
                    "content exceeds {MAX_WRITE_BYTES} byte write limit ({} bytes)",
                    content.len()
                ),
            });
        }
        let create_dirs = input.get_bool("create_dirs").unwrap_or(true);
        let (canonical_root, target) =
            resolve_writable_confined_path("write_file", &ctx.workspace_root, Path::new(raw_path))?;

        let previous = if target.exists() {
            fs::read_to_string(&target).ok()
        } else {
            None
        };

        if let Some(parent) = target.parent() {
            if !parent.exists() {
                if !create_dirs {
                    return Err(AgentError::ToolExecution {
                        tool: "write_file".to_string(),
                        message: format!(
                            "parent directory does not exist for '{raw_path}' (create_dirs=false)"
                        ),
                    });
                }
                fs::create_dir_all(parent).map_err(|err| AgentError::ToolExecution {
                    tool: "write_file".to_string(),
                    message: format!("failed to create parent directory for '{raw_path}': {err}"),
                })?;
            }
            let canon_parent = fs::canonicalize(parent).map_err(|err| AgentError::ToolExecution {
                tool: "write_file".to_string(),
                message: format!("failed to verify parent directory for '{raw_path}': {err}"),
            })?;
            if !canon_parent.starts_with(&canonical_root) {
                return Err(AgentError::ToolExecution {
                    tool: "write_file".to_string(),
                    message: format!("path escapes workspace root and is denied: {raw_path}"),
                });
            }
        }

        fs::write(&target, content.as_bytes()).map_err(|err| AgentError::ToolExecution {
            tool: "write_file".to_string(),
            message: format!("failed to write '{raw_path}': {err}"),
        })?;

        let verb = if previous.is_some() {
            "Updated"
        } else {
            "Created"
        };
        let diff = build_unified_diff(raw_path, previous.as_deref().unwrap_or(""), content);
        Ok(ToolOutput::ok(format!(
            "{verb} '{raw_path}' ({} bytes).\n{diff}",
            content.len()
        )))
    }
}

/// Workspace-confined exact search-and-replace editor with unified diff previews.
pub struct EditFileTool;

impl Tool for EditFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".to_string(),
            description: "Apply an exact search-and-replace edit to an existing UTF-8 file inside the workspace".to_string(),
            safety: ToolSafety::WorkspaceWrite,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Relative UTF-8 file path inside workspace_root"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact existing text block to replace (must uniquely match unless replace_all=true)"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text"
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every occurrence instead of requiring a unique match (default false)"
                    }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }

    fn preview_approval(&self, input: &ToolInput, ctx: &ToolContext) -> Result<String> {
        let (raw_path, _, original, updated, count) = compute_edit_plan(input, ctx)?;
        let diff = build_unified_diff(&raw_path, &original, &updated);
        Ok(format!(
            "Edit file: {raw_path} ({count} replacement(s))\n{diff}"
        ))
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let (raw_path, target, original, updated, count) = compute_edit_plan(input, ctx)?;
        fs::write(&target, updated.as_bytes()).map_err(|err| AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("failed to write edited file '{raw_path}': {err}"),
        })?;
        let diff = build_unified_diff(&raw_path, &original, &updated);
        Ok(ToolOutput::ok(format!(
            "Edited '{raw_path}' ({count} replacement(s)).\n{diff}"
        )))
    }
}

fn compute_edit_plan(
    input: &ToolInput,
    ctx: &ToolContext,
) -> Result<(String, PathBuf, String, String, usize)> {
    let raw_path = extract_required_path("edit_file", input)?.to_string();
    let old_text = input.get("old_text").ok_or_else(|| AgentError::ToolExecution {
        tool: "edit_file".to_string(),
        message: "missing required `old_text` field".to_string(),
    })?;
    if old_text.is_empty() {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: "`old_text` must not be empty".to_string(),
        });
    }
    let new_text = input.get("new_text").ok_or_else(|| AgentError::ToolExecution {
        tool: "edit_file".to_string(),
        message: "missing required `new_text` field".to_string(),
    })?;
    let replace_all = input.get_bool("replace_all").unwrap_or(false);

    let (_, target) =
        resolve_writable_confined_path("edit_file", &ctx.workspace_root, Path::new(&raw_path))?;
    if !target.exists() {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("file does not exist: '{raw_path}' (use write_file to create it)"),
        });
    }
    let meta = fs::metadata(&target).map_err(|err| AgentError::ToolExecution {
        tool: "edit_file".to_string(),
        message: format!("failed to inspect '{raw_path}': {err}"),
    })?;
    if !meta.is_file() {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("path is not a regular file: '{raw_path}'"),
        });
    }
    if meta.len() > MAX_SLICED_FILE_BYTES {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("file '{raw_path}' exceeds {MAX_SLICED_FILE_BYTES} byte edit limit"),
        });
    }

    let original = fs::read_to_string(&target).map_err(|err| AgentError::ToolExecution {
        tool: "edit_file".to_string(),
        message: format!("failed to read '{raw_path}': {err}"),
    })?;

    let file_uses_crlf = original.contains("\r\n");
    let adapt_crlf = |s: &str| -> String {
        if !file_uses_crlf || !s.contains('\n') {
            return s.to_string();
        }
        // Normalize CRLF -> LF first to avoid doubling `\r`, then expand to CRLF.
        s.replace("\r\n", "\n").replace('\n', "\r\n")
    };

    // Try exact match first; if the file uses CRLF and the model sent LF, adapt line endings cleanly.
    let (effective_old, effective_new) = if original.contains(old_text) {
        (old_text.to_string(), adapt_crlf(new_text))
    } else if file_uses_crlf && !old_text.contains("\r\n") {
        let crlf_old = adapt_crlf(old_text);
        if original.contains(&crlf_old) {
            (crlf_old, adapt_crlf(new_text))
        } else {
            (old_text.to_string(), adapt_crlf(new_text))
        }
    } else {
        (old_text.to_string(), adapt_crlf(new_text))
    };

    let count = original.matches(&effective_old).count();
    if count == 0 {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!(
                "`old_text` was not found in '{raw_path}'; read the file first and copy exact surrounding lines"
            ),
        });
    }
    if count > 1 && !replace_all {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!(
                "`old_text` matched {count} locations in '{raw_path}'; include more surrounding context or set replace_all=true"
            ),
        });
    }

    let replacements = if replace_all { count } else { 1 };
    // Precompute projected byte length before allocating replacement buffer to prevent OOM.
    let removed_bytes = replacements
        .checked_mul(effective_old.len())
        .ok_or_else(|| AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: "edited file size overflowed bounds".to_string(),
        })?;
    let added_bytes = replacements
        .checked_mul(effective_new.len())
        .ok_or_else(|| AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("edited file exceeds {MAX_SLICED_FILE_BYTES} byte limit"),
        })?;
    let projected_len = original
        .len()
        .saturating_sub(removed_bytes)
        .checked_add(added_bytes)
        .ok_or_else(|| AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!("edited file exceeds {MAX_SLICED_FILE_BYTES} byte limit"),
        })?;
    if projected_len > MAX_SLICED_FILE_BYTES as usize {
        return Err(AgentError::ToolExecution {
            tool: "edit_file".to_string(),
            message: format!(
                "edited file would be {projected_len} bytes, exceeding {MAX_SLICED_FILE_BYTES} byte limit"
            ),
        });
    }

    let updated = if replace_all {
        original.replace(&effective_old, &effective_new)
    } else {
        original.replacen(&effective_old, &effective_new, 1)
    };

    Ok((raw_path, target, original, updated, replacements))
}

/// Workspace-scoped command execution tool with timeout, output caps, hidden Windows console,
/// and cooperative cancellation.
pub struct RunCommandTool;

impl Tool for RunCommandTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_command".to_string(),
            description: "Run a shell command inside the workspace directory (PowerShell on Windows, sh on Unix) with timeout and bounded output capture".to_string(),
            safety: ToolSafety::CommandExecution,
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command line to execute"
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional relative subdirectory inside workspace_root (default '.')"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Timeout in seconds (1..=120, default 30)"
                    }
                },
                "required": ["command"]
            }),
        }
    }

    fn preview_approval(&self, input: &ToolInput, ctx: &ToolContext) -> Result<String> {
        let command = input
            .get("command")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AgentError::ToolExecution {
                tool: "run_command".to_string(),
                message: "command must not be empty".to_string(),
            })?;
        let rel_cwd = input
            .get("cwd")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let timeout = input
            .get_u64("timeout_secs")
            .unwrap_or(DEFAULT_CMD_TIMEOUT_SECS)
            .clamp(1, MAX_CMD_TIMEOUT_SECS);
        let (_, abs_cwd) =
            resolve_existing_confined_path("run_command", &ctx.workspace_root, Path::new(rel_cwd))?;
        if !abs_cwd.is_dir() {
            return Err(AgentError::ToolExecution {
                tool: "run_command".to_string(),
                message: format!("cwd is not a directory: {rel_cwd}"),
            });
        }
        Ok(format!(
            "Note: Shell commands run with your OS user permissions (not OS-sandboxed to the workspace).\nWorking directory: {}\nTimeout: {timeout}s\nCommand:\n{command}",
            abs_cwd.display()
        ))
    }

    fn execute(&self, input: &ToolInput, ctx: &ToolContext) -> Result<ToolOutput> {
        let command = input
            .get("command")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AgentError::ToolExecution {
                tool: "run_command".to_string(),
                message: "command must not be empty".to_string(),
            })?;
        let rel_cwd = input
            .get("cwd")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let timeout_secs = input
            .get_u64("timeout_secs")
            .unwrap_or(DEFAULT_CMD_TIMEOUT_SECS)
            .clamp(1, MAX_CMD_TIMEOUT_SECS);

        let (_, abs_cwd) =
            resolve_existing_confined_path("run_command", &ctx.workspace_root, Path::new(rel_cwd))?;
        if !abs_cwd.is_dir() {
            return Err(AgentError::ToolExecution {
                tool: "run_command".to_string(),
                message: format!("cwd is not a directory: {rel_cwd}"),
            });
        }

        let mut cmd = build_shell_command(command, &abs_cwd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|err| AgentError::ToolExecution {
            tool: "run_command".to_string(),
            message: format!("failed to spawn shell command: {err}"),
        })?;

        let stdout_rx = child.stdout.take().map(spawn_bounded_reader);
        let stderr_rx = child.stderr.take().map(spawn_bounded_reader);

        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut timed_out = false;
        let mut cancelled = false;
        let exit_status = loop {
            if ctx.is_cancelled() {
                cancelled = true;
                terminate_process_tree(&mut child);
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        terminate_process_tree(&mut child);
                        break None;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    terminate_process_tree(&mut child);
                    let _ = recv_bounded_reader(stdout_rx);
                    let _ = recv_bounded_reader(stderr_rx);
                    return Err(AgentError::ToolExecution {
                        tool: "run_command".to_string(),
                        message: format!("failed while waiting for command: {err}"),
                    });
                }
            }
        };

        let (stdout_text, stdout_trunc) = recv_bounded_reader(stdout_rx);
        let (stderr_text, stderr_trunc) = recv_bounded_reader(stderr_rx);

        if cancelled {
            return Err(AgentError::Cancelled);
        }

        let combined = format_command_streams(
            &stdout_text,
            stdout_trunc,
            &stderr_text,
            stderr_trunc,
        );

        if timed_out {
            let msg = if combined.is_empty() {
                format!("command timed out after {timeout_secs}s")
            } else {
                format!("command timed out after {timeout_secs}s\n{combined}")
            };
            return Ok(ToolOutput::error(msg));
        }

        let status = exit_status.expect("completed child must produce ExitStatus");
        let code_display = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "terminated".to_string());
        let body = if combined.is_empty() {
            format!("exit code: {code_display}\n(no output)")
        } else {
            format!("exit code: {code_display}\n{combined}")
        };

        if status.success() {
            Ok(ToolOutput::ok(body))
        } else {
            Ok(ToolOutput::error(body))
        }
    }
}

fn terminate_process_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let pid = child.id().to_string();
        let mut killer = ProcessCommand::new(resolve_system_exe("taskkill.exe"));
        killer
            .args(["/F", "/T", "/PID", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = killer.status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn resolve_system_exe(exe_name: &str) -> PathBuf {
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let full = sys_root.join("System32").join(exe_name);
    if full.is_file() {
        full
    } else {
        PathBuf::from(exe_name)
    }
}

#[cfg(windows)]
fn build_shell_command(command: &str, cwd: &Path) -> ProcessCommand {
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let ps = sys_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let exe = if ps.is_file() {
        ps
    } else {
        PathBuf::from("powershell.exe")
    };
    let mut cmd = ProcessCommand::new(exe);
    cmd.arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(command)
        .current_dir(cwd)
        .creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
fn build_shell_command(command: &str, cwd: &Path) -> ProcessCommand {
    let mut cmd = ProcessCommand::new("sh");
    cmd.arg("-c").arg(command).current_dir(cwd);
    cmd
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
) -> mpsc::Receiver<(String, bool)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut collected = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut truncated = false;
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if collected.len() < MAX_CMD_STREAM_BYTES {
                        let remaining = MAX_CMD_STREAM_BYTES - collected.len();
                        let take = n.min(remaining);
                        collected.extend_from_slice(&chunk[..take]);
                        if take < n {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send((
            String::from_utf8_lossy(&collected).into_owned(),
            truncated,
        ));
    });
    rx
}

fn recv_bounded_reader(rx: Option<mpsc::Receiver<(String, bool)>>) -> (String, bool) {
    rx.and_then(|r| r.recv_timeout(READER_DRAIN_TIMEOUT).ok())
        .unwrap_or_else(|| (String::new(), false))
}

fn format_command_streams(
    stdout: &str,
    stdout_trunc: bool,
    stderr: &str,
    stderr_trunc: bool,
) -> String {
    let mut parts = Vec::new();
    let out_trim = stdout.trim_end();
    if !out_trim.is_empty() {
        let mut block = format!("stdout:\n{out_trim}");
        if stdout_trunc {
            block.push_str("\n... [stdout truncated at 64 KiB]");
        }
        parts.push(block);
    }
    let err_trim = stderr.trim_end();
    if !err_trim.is_empty() {
        let mut block = format!("stderr:\n{err_trim}");
        if stderr_trunc {
            block.push_str("\n... [stderr truncated at 64 KiB]");
        }
        parts.push(block);
    }
    parts.join("\n\n")
}

fn extract_required_path<'a>(tool: &str, input: &'a ToolInput) -> Result<&'a str> {
    input
        .get("path")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| AgentError::ToolExecution {
            tool: tool.to_string(),
            message: "file path must not be empty".to_string(),
        })
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS
        .iter()
        .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

fn validate_relative_components(tool: &str, requested: &Path, forbid_git: bool) -> Result<()> {
    let mut depth: usize = 0;
    for component in requested.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                return Err(AgentError::ToolExecution {
                    tool: tool.to_string(),
                    message: format!(
                        "path escapes workspace root and is denied: {}",
                        requested.display()
                    ),
                });
            }
            Component::CurDir => {}
            Component::Normal(part) => {
                if forbid_git && part.to_string_lossy().eq_ignore_ascii_case(".git") {
                    return Err(AgentError::ToolExecution {
                        tool: tool.to_string(),
                        message: format!(
                            "writing inside .git metadata directory is denied: {}",
                            requested.display()
                        ),
                    });
                }
                depth += 1;
            }
            Component::ParentDir => {
                if depth == 0 {
                    return Err(AgentError::ToolExecution {
                        tool: tool.to_string(),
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
    Ok(())
}

fn resolve_existing_confined_path(
    tool: &str,
    workspace_root: &Path,
    requested: &Path,
) -> Result<(PathBuf, PathBuf)> {
    validate_relative_components(tool, requested, false)?;

    let canonical_root = fs::canonicalize(workspace_root).map_err(|err| AgentError::ToolExecution {
        tool: tool.to_string(),
        message: format!("failed to resolve workspace root: {err}"),
    })?;

    if !canonical_root.is_dir() {
        return Err(AgentError::ToolExecution {
            tool: tool.to_string(),
            message: format!(
                "workspace path is not a directory: {}",
                workspace_root.display()
            ),
        });
    }

    let joined = canonical_root.join(requested);
    let canonical_target = fs::canonicalize(&joined).map_err(|err| AgentError::ToolExecution {
        tool: tool.to_string(),
        message: format!("failed to resolve '{}': {err}", requested.display()),
    })?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(AgentError::ToolExecution {
            tool: tool.to_string(),
            message: format!(
                "path escapes workspace root and is denied: {}",
                requested.display()
            ),
        });
    }

    Ok((canonical_root, canonical_target))
}

fn resolve_writable_confined_path(
    tool: &str,
    workspace_root: &Path,
    requested: &Path,
) -> Result<(PathBuf, PathBuf)> {
    validate_relative_components(tool, requested, true)?;

    let canonical_root = fs::canonicalize(workspace_root).map_err(|err| AgentError::ToolExecution {
        tool: tool.to_string(),
        message: format!("failed to resolve workspace root: {err}"),
    })?;

    if !canonical_root.is_dir() {
        return Err(AgentError::ToolExecution {
            tool: tool.to_string(),
            message: format!(
                "workspace path is not a directory: {}",
                workspace_root.display()
            ),
        });
    }

    let normalized_rel: PathBuf = requested
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    if normalized_rel.as_os_str().is_empty() {
        return Err(AgentError::ToolExecution {
            tool: tool.to_string(),
            message: "target file path must not point to the workspace root directory".to_string(),
        });
    }

    let joined = canonical_root.join(&normalized_rel);

    // If the target already exists (or is a symlink), canonicalize it to reject symlink/junction escapes
    // and resolved `.git` aliases.
    if let Ok(sym_meta) = fs::symlink_metadata(&joined) {
        if sym_meta.file_type().is_symlink() {
            return Err(AgentError::ToolExecution {
                tool: tool.to_string(),
                message: format!(
                    "writing through symlink target is denied: {}",
                    requested.display()
                ),
            });
        }
        let canon_target = fs::canonicalize(&joined).map_err(|err| AgentError::ToolExecution {
            tool: tool.to_string(),
            message: format!("failed to resolve '{}': {err}", requested.display()),
        })?;
        if !canon_target.starts_with(&canonical_root) {
            return Err(AgentError::ToolExecution {
                tool: tool.to_string(),
                message: format!(
                    "path escapes workspace root and is denied: {}",
                    requested.display()
                ),
            });
        }
        reject_resolved_git_path(tool, &canonical_root, &canon_target, requested)?;
        if canon_target.is_dir() {
            return Err(AgentError::ToolExecution {
                tool: tool.to_string(),
                message: format!("target path is a directory: {}", requested.display()),
            });
        }
        return Ok((canonical_root, canon_target));
    }

    // For new files, verify the deepest existing ancestor stays confined within workspace_root
    // and does not resolve inside `.git`.
    let mut ancestor = joined.parent();
    while let Some(dir) = ancestor {
        if fs::symlink_metadata(dir).is_ok() {
            let canon_ancestor = fs::canonicalize(dir).map_err(|err| AgentError::ToolExecution {
                tool: tool.to_string(),
                message: format!("failed to resolve parent of '{}': {err}", requested.display()),
            })?;
            if !canon_ancestor.starts_with(&canonical_root) {
                return Err(AgentError::ToolExecution {
                    tool: tool.to_string(),
                    message: format!(
                        "path escapes workspace root and is denied: {}",
                        requested.display()
                    ),
                });
            }
            reject_resolved_git_path(tool, &canonical_root, &canon_ancestor, requested)?;
            if !canon_ancestor.is_dir() {
                return Err(AgentError::ToolExecution {
                    tool: tool.to_string(),
                    message: format!(
                        "parent path is not a directory for '{}'",
                        requested.display()
                    ),
                });
            }
            let tail = joined.strip_prefix(dir).map_err(|_| AgentError::ToolExecution {
                tool: tool.to_string(),
                message: format!("failed to construct target path for '{}'", requested.display()),
            })?;
            return Ok((canonical_root, canon_ancestor.join(tail)));
        }
        ancestor = dir.parent();
    }

    Err(AgentError::ToolExecution {
        tool: tool.to_string(),
        message: format!("failed to resolve workspace root for '{}'", requested.display()),
    })
}

fn reject_resolved_git_path(
    tool: &str,
    canonical_root: &Path,
    resolved: &Path,
    requested: &Path,
) -> Result<()> {
    if let Ok(rel) = resolved.strip_prefix(canonical_root) {
        for comp in rel.components() {
            if let Component::Normal(part) = comp
                && part.to_string_lossy().eq_ignore_ascii_case(".git")
            {
                return Err(AgentError::ToolExecution {
                    tool: tool.to_string(),
                    message: format!(
                        "writing inside .git metadata directory is denied: {}",
                        requested.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Builds a concise unified-style diff preview between `before` and `after`.
pub fn build_unified_diff(path: &str, before: &str, after: &str) -> String {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    if old_lines == new_lines {
        if before == after {
            return format!("--- a/{path}\n+++ b/{path}\n(no changes)");
        }
        return format!(
            "--- a/{path}\n+++ b/{path}\n(line endings or trailing newline changed: {} bytes -> {} bytes)",
            before.len(),
            after.len()
        );
    }

    // Trim matching prefix and suffix so targeted edits produce focused hunks.
    let mut prefix = 0;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let ctx_before_start = prefix.saturating_sub(3);
    let old_mid_end = old_lines.len() - suffix;
    let new_mid_end = new_lines.len() - suffix;
    let ctx_after_end = (old_mid_end + 3).min(old_lines.len());

    let old_count = (ctx_after_end).saturating_sub(ctx_before_start);
    let new_count = (new_mid_end + (ctx_after_end - old_mid_end)).saturating_sub(ctx_before_start);

    let mut diff_lines = Vec::new();
    diff_lines.push(format!("--- a/{path}"));
    diff_lines.push(format!("+++ b/{path}"));
    diff_lines.push(format!(
        "@@ -{},{} +{},{} @@",
        ctx_before_start + 1,
        old_count,
        ctx_before_start + 1,
        new_count
    ));

    let mut body_lines = Vec::new();
    for line in &old_lines[ctx_before_start..prefix] {
        body_lines.push(format!(" {line}"));
    }
    for line in &old_lines[prefix..old_mid_end] {
        body_lines.push(format!("-{line}"));
    }
    for line in &new_lines[prefix..new_mid_end] {
        body_lines.push(format!("+{line}"));
    }
    for line in &old_lines[old_mid_end..ctx_after_end] {
        body_lines.push(format!(" {line}"));
    }

    if body_lines.len() > MAX_DIFF_LINES {
        let omitted = body_lines.len() - MAX_DIFF_LINES;
        body_lines.truncate(MAX_DIFF_LINES);
        body_lines.push(format!("... ({omitted} more diff lines omitted)"));
    }

    diff_lines.extend(body_lines);
    diff_lines.join("\n")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leuild-tools-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("should create temp workspace");
        dir
    }

    #[test]
    fn default_registry_contains_full_working_toolbelt() {
        let registry = ToolRegistry::with_defaults();
        let specs = registry.specs();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "echo",
                "edit_file",
                "list_dir",
                "read_file",
                "run_command",
                "search_files",
                "workspace_info",
                "write_file",
            ]
        );
        assert_eq!(
            registry.get("read_file").unwrap().safety(),
            ToolSafety::ReadOnly
        );
        assert_eq!(
            registry.get("write_file").unwrap().safety(),
            ToolSafety::WorkspaceWrite
        );
        assert_eq!(
            registry.get("edit_file").unwrap().safety(),
            ToolSafety::WorkspaceWrite
        );
        assert_eq!(
            registry.get("run_command").unwrap().safety(),
            ToolSafety::CommandExecution
        );
    }

    #[test]
    fn echo_tool_validates_non_empty_input_and_json_conversion() {
        let registry = ToolRegistry::with_defaults();
        let ctx = ToolContext::new(".");

        let input = ToolInput::from_json_value(&json!({"text": "hello json"}));
        let ok = registry
            .execute("echo", &input, &ctx)
            .expect("echo should succeed");
        assert_eq!(ok.content, "hello json");

        let err = registry.execute("echo", &ToolInput::from_raw("   "), &ctx);
        assert!(matches!(err, Err(AgentError::ToolExecution { .. })));
    }

    #[test]
    fn working_tools_list_search_read_write_edit_and_confine_paths() {
        let ws = temp_workspace("crud");
        let ctx = ToolContext::new(&ws);
        let registry = ToolRegistry::with_defaults();

        // 1. write_file creates nested dirs and refuses .git / traversal
        let write_out = registry
            .execute(
                "write_file",
                &ToolInput::from_json_value(&json!({
                    "path": "src/demo.txt",
                    "content": "line one\nhello agent\nline three\n"
                })),
                &ctx,
            )
            .expect("write_file should succeed");
        assert!(write_out.content.contains("+hello agent"));

        assert!(
            registry
                .execute(
                    "write_file",
                    &ToolInput::from_json_value(&json!({
                        "path": "../escape.txt",
                        "content": "nope"
                    })),
                    &ctx
                )
                .is_err()
        );
        assert!(
            registry
                .execute(
                    "write_file",
                    &ToolInput::from_json_value(&json!({
                        "path": ".git/hooks/pre-commit",
                        "content": "nope"
                    })),
                    &ctx
                )
                .is_err()
        );

        // 2. list_dir and search_files find it
        let list_out = registry
            .execute("list_dir", &ToolInput::from_json_value(&json!({})), &ctx)
            .expect("list_dir should succeed");
        assert!(list_out.content.contains("src/"));
        assert!(list_out.content.contains("demo.txt"));

        let search_out = registry
            .execute(
                "search_files",
                &ToolInput::from_json_value(&json!({ "query": "HELLO AGENT" })),
                &ctx,
            )
            .expect("search_files should match case-insensitively");
        assert!(search_out.content.contains("src/demo.txt:2: hello agent"));

        // 3. read_file with line range returns numbered lines
        let sliced = registry
            .execute(
                "read_file",
                &ToolInput::from_json_value(&json!({
                    "path": "src/demo.txt",
                    "start_line": 2,
                    "end_line": 3
                })),
                &ctx,
            )
            .expect("sliced read_file should succeed");
        assert!(sliced.content.contains("2: hello agent"));
        assert!(sliced.content.contains("3: line three"));

        // 4. edit_file applies exact replacement & generates unified diff
        let edit_out = registry
            .execute(
                "edit_file",
                &ToolInput::from_json_value(&json!({
                    "path": "src/demo.txt",
                    "old_text": "hello agent",
                    "new_text": "hello working agent"
                })),
                &ctx,
            )
            .expect("edit_file should succeed");
        assert!(edit_out.content.contains("-hello agent"));
        assert!(edit_out.content.contains("+hello working agent"));
        assert_eq!(
            fs::read_to_string(ws.join("src/demo.txt")).unwrap(),
            "line one\nhello working agent\nline three\n"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn run_command_captures_output_nonzero_exit_and_cancellation() {
        let ws = temp_workspace("cmd");
        let registry = ToolRegistry::with_defaults();
        let ctx = ToolContext::new(&ws);

        let ok = registry
            .execute(
                "run_command",
                &ToolInput::from_json_value(&json!({ "command": "echo cmd-works" })),
                &ctx,
            )
            .expect("echo command should run");
        assert!(!ok.is_error);
        assert!(ok.content.contains("cmd-works"));

        let fail_cmd = if cfg!(windows) {
            "exit 7"
        } else {
            "exit 7"
        };
        let nonzero = registry
            .execute(
                "run_command",
                &ToolInput::from_json_value(&json!({ "command": fail_cmd })),
                &ctx,
            )
            .expect("non-zero exit should return recoverable ToolOutput::error");
        assert!(nonzero.is_error);
        assert!(nonzero.content.contains("exit code: 7"));

        // Pre-cancelled context aborts quickly with AgentError::Cancelled.
        let cancel = Arc::new(AtomicBool::new(true));
        let cancel_ctx = ToolContext::with_cancel(&ws, cancel);
        let cancelled = registry.execute(
            "run_command",
            &ToolInput::from_json_value(&json!({ "command": "echo skipped" })),
            &cancel_ctx,
        );
        assert!(matches!(cancelled, Err(AgentError::Cancelled)));

        let _ = fs::remove_dir_all(&ws);
    }
}

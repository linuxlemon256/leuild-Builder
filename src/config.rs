use std::env;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{AgentError, Result};

/// Default name assigned to the agent instance.
pub const DEFAULT_AGENT_NAME: &str = "leuild-builder";
/// Default maximum number of reasoning/tool steps per task.
pub const DEFAULT_MAX_STEPS: usize = 24;
/// Upper bound on step budget to prevent accidental runaway loops.
pub const MAX_ALLOWED_STEPS: usize = 128;
/// Default offline provider model identifier.
pub const DEFAULT_MODEL: &str = "local-rule-v1";
/// Default HTTP request timeout in seconds for remote LLM API calls.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Maximum allowed HTTP timeout in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Default max output tokens requested from remote LLM providers.
pub const DEFAULT_MAX_TOKENS: u32 = 2048;
/// Maximum allowed output token setting.
pub const MAX_ALLOWED_TOKENS: u32 = 65536;
/// Default bind address for the local HTTP API server (loopback only).
pub const DEFAULT_SERVER_BIND: &str = "127.0.0.1:8787";
const MAX_MODEL_NAME_LEN: usize = 128;

/// Supported provider wire protocols.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiProtocol {
    #[default]
    #[serde(alias = "local", alias = "offline")]
    LocalRule,
    #[serde(
        rename = "openai-compatible",
        alias = "openai",
        alias = "open-ai-compatible"
    )]
    OpenAiCompatible,
    #[serde(alias = "google")]
    Gemini,
    #[serde(alias = "claude")]
    Anthropic,
}

impl ApiProtocol {
    pub const ALL: [Self; 4] = [
        Self::LocalRule,
        Self::OpenAiCompatible,
        Self::Gemini,
        Self::Anthropic,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local" | "local-rule" | "local_rule" | "offline" => Some(Self::LocalRule),
            "openai" | "openai-compatible" | "openai_compatible" | "compatible" => {
                Some(Self::OpenAiCompatible)
            }
            "gemini" | "google" => Some(Self::Gemini),
            "anthropic" | "claude" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalRule => "local-rule",
            Self::OpenAiCompatible => "openai",
            Self::Gemini => "gemini",
            Self::Anthropic => "anthropic",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::LocalRule => "",
            Self::OpenAiCompatible => "https://api.openai.com/v1",
            Self::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            Self::Anthropic => "https://api.anthropic.com/v1",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::LocalRule => DEFAULT_MODEL,
            Self::OpenAiCompatible => "gpt-4o-mini",
            Self::Gemini => "gemini-2.5-flash",
            Self::Anthropic => "claude-sonnet-4-5",
        }
    }

    pub fn standard_key_env(self) -> Option<&'static str> {
        match self {
            Self::LocalRule => None,
            Self::OpenAiCompatible => Some("OPENAI_API_KEY"),
            Self::Gemini => Some("GEMINI_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
        }
    }

    pub fn is_remote(self) -> bool {
        !matches!(self, Self::LocalRule)
    }
}

impl fmt::Display for ApiProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Controls which categories of tools execute automatically or require confirmation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    ReadOnly,
    #[default]
    Ask,
    WorkspaceWrite,
}

impl PermissionMode {
    pub const ALL: [Self; 3] = [Self::Ask, Self::WorkspaceWrite, Self::ReadOnly];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read-only" | "readonly" | "read_only" | "ro" => Some(Self::ReadOnly),
            "ask" | "confirm" | "prompt" => Some(Self::Ask),
            "workspace-write" | "workspace_write" | "write" | "edit" => {
                Some(Self::WorkspaceWrite)
            }
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Ask => "ask",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Runtime configuration for [`crate::Agent`], remote LLM providers, and CLI/GUI.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub agent_name: String,
    pub workspace_root: PathBuf,
    pub max_steps: usize,
    pub protocol: ApiProtocol,
    pub api_base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    pub permission_mode: PermissionMode,
    pub verbose: bool,
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_state = match self.api_key.as_deref().map(str::trim) {
            Some(k) if !k.is_empty() => "<redacted>",
            _ => "<unset>",
        };
        f.debug_struct("AgentConfig")
            .field("agent_name", &self.agent_name)
            .field("workspace_root", &self.workspace_root)
            .field("max_steps", &self.max_steps)
            .field("protocol", &self.protocol)
            .field("api_base_url", &self.api_base_url)
            .field("api_key", &key_state)
            .field("model", &self.model)
            .field("timeout_secs", &self.timeout_secs)
            .field("max_tokens", &self.max_tokens)
            .field("permission_mode", &self.permission_mode)
            .field("verbose", &self.verbose)
            .finish()
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            agent_name: DEFAULT_AGENT_NAME.to_string(),
            workspace_root: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_steps: DEFAULT_MAX_STEPS,
            protocol: ApiProtocol::LocalRule,
            api_base_url: None,
            api_key: None,
            model: DEFAULT_MODEL.to_string(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_tokens: DEFAULT_MAX_TOKENS,
            permission_mode: PermissionMode::default(),
            verbose: false,
        }
    }
}

impl AgentConfig {
    /// Loads and validates configuration from process environment variables (`LEUILD_*`
    /// plus standard provider key fallback when `LEUILD_API_KEY` is unset/empty).
    pub fn from_env() -> Result<Self> {
        let mut config = Self::from_env_unvalidated()?;
        config.apply_standard_key_fallback_env()?;
        config.validate()?;
        Ok(config)
    }

    /// Loads `LEUILD_*` environment variables without final validation or provider-specific
    /// fallback key resolution, so CLI `--provider` overrides never inherit another provider's key.
    pub fn from_env_unvalidated() -> Result<Self> {
        Self::from_lookup_result_unvalidated(|key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(AgentError::Config(format!(
                "{key} contains invalid UTF-8"
            ))),
        })
    }

    /// Loads and validates configuration using a custom lookup function for deterministic testing.
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut config = Self::from_lookup_unvalidated(&lookup)?;
        config.apply_standard_key_fallback(&lookup);
        config.validate()?;
        Ok(config)
    }

    /// Loads `LEUILD_*` configuration using a custom lookup without final validation
    /// or provider-specific fallback key resolution.
    pub fn from_lookup_unvalidated<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_lookup_result_unvalidated(|key| Ok(lookup(key)))
    }

    /// Resolves the active protocol's standard API key env var (`OPENAI_API_KEY` /
    /// `GEMINI_API_KEY` / `ANTHROPIC_API_KEY`) when `api_key` is currently unset or empty.
    pub fn apply_standard_key_fallback_env(&mut self) -> Result<()> {
        if self.has_api_key() {
            return Ok(());
        }
        if let Some(std_env) = self.protocol.standard_key_env() {
            match env::var(std_env) {
                Ok(val) => {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        self.api_key = Some(trimmed.to_string());
                    }
                }
                Err(env::VarError::NotPresent) => {}
                Err(env::VarError::NotUnicode(_)) => {
                    return Err(AgentError::Config(format!(
                        "{std_env} contains invalid UTF-8"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Resolves the active protocol's standard API key using a custom lookup function.
    pub fn apply_standard_key_fallback<F>(&mut self, lookup: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        if self.has_api_key() {
            return;
        }
        if let Some(std_env) = self.protocol.standard_key_env()
            && let Some(val) = lookup(std_env)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                self.api_key = Some(trimmed.to_string());
            }
        }
    }

    fn from_lookup_result_unvalidated<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Result<Option<String>>,
    {
        let mut config = Self::default();

        if let Some(name) = lookup("LEUILD_AGENT_NAME")? {
            config.agent_name = name.trim().to_string();
        }

        if let Some(workspace) = lookup("LEUILD_WORKSPACE")? {
            config.workspace_root = PathBuf::from(workspace.trim());
        }

        if let Some(raw_steps) = lookup("LEUILD_MAX_STEPS")? {
            let parsed = raw_steps.trim().parse::<usize>().map_err(|_| {
                AgentError::Config(format!(
                    "LEUILD_MAX_STEPS must be a positive integer, got '{raw_steps}'"
                ))
            })?;
            config.max_steps = parsed;
        }

        if let Some(raw_provider) = lookup("LEUILD_PROVIDER")? {
            let protocol = ApiProtocol::parse(&raw_provider).ok_or_else(|| {
                AgentError::Config(format!(
                    "LEUILD_PROVIDER must be one of local-rule/openai/gemini/anthropic, got '{raw_provider}'"
                ))
            })?;
            config.protocol = protocol;
            config.model = protocol.default_model().to_string();
        }

        if let Some(base_url) = lookup("LEUILD_API_BASE_URL")? {
            let trimmed = base_url.trim();
            if !trimmed.is_empty() {
                config.api_base_url = Some(trimmed.to_string());
            }
        }

        if let Some(key) = lookup("LEUILD_API_KEY")? {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                config.api_key = Some(trimmed.to_string());
            }
        }

        if let Some(model) = lookup("LEUILD_MODEL")? {
            config.model = model.trim().to_string();
        }

        if let Some(raw_timeout) = lookup("LEUILD_TIMEOUT_SECS")? {
            let parsed = raw_timeout.trim().parse::<u64>().map_err(|_| {
                AgentError::Config(format!(
                    "LEUILD_TIMEOUT_SECS must be a positive integer, got '{raw_timeout}'"
                ))
            })?;
            config.timeout_secs = parsed;
        }

        if let Some(raw_tokens) = lookup("LEUILD_MAX_TOKENS")? {
            let parsed = raw_tokens.trim().parse::<u32>().map_err(|_| {
                AgentError::Config(format!(
                    "LEUILD_MAX_TOKENS must be a positive integer, got '{raw_tokens}'"
                ))
            })?;
            config.max_tokens = parsed;
        }

        if let Some(raw_mode) = lookup("LEUILD_PERMISSION_MODE")? {
            let mode = PermissionMode::parse(&raw_mode).ok_or_else(|| {
                AgentError::Config(format!(
                    "LEUILD_PERMISSION_MODE must be one of read-only/ask/workspace-write, got '{raw_mode}'"
                ))
            })?;
            config.permission_mode = mode;
        }

        if let Some(raw_verbose) = lookup("LEUILD_VERBOSE")? {
            config.verbose = parse_bool_flag("LEUILD_VERBOSE", &raw_verbose)?;
        }

        Ok(config)
    }

    /// Returns the effective base URL (trimmed of trailing `/`) for the active protocol.
    pub fn effective_base_url(&self) -> String {
        let raw = self
            .api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| self.protocol.default_base_url());
        raw.trim_end_matches('/').to_string()
    }

    /// Returns true if a non-empty API key is configured.
    pub fn has_api_key(&self) -> bool {
        self.api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| !v.is_empty())
    }

    /// Validates configuration invariants before starting the agent.
    pub fn validate(&self) -> Result<()> {
        if self.agent_name.trim().is_empty() {
            return Err(AgentError::Config(
                "agent_name must not be empty".to_string(),
            ));
        }

        validate_model_name(&self.model, self.protocol)?;

        if self.workspace_root.as_os_str().is_empty()
            || self.workspace_root.to_string_lossy().trim().is_empty()
        {
            return Err(AgentError::Config(
                "workspace_root must not be empty".to_string(),
            ));
        }

        if self.max_steps == 0 || self.max_steps > MAX_ALLOWED_STEPS {
            return Err(AgentError::Config(format!(
                "max_steps must be between 1 and {MAX_ALLOWED_STEPS}, got {}",
                self.max_steps
            )));
        }

        if self.timeout_secs == 0 || self.timeout_secs > MAX_TIMEOUT_SECS {
            return Err(AgentError::Config(format!(
                "timeout_secs must be between 1 and {MAX_TIMEOUT_SECS}, got {}",
                self.timeout_secs
            )));
        }

        if self.max_tokens == 0 || self.max_tokens > MAX_ALLOWED_TOKENS {
            return Err(AgentError::Config(format!(
                "max_tokens must be between 1 and {MAX_ALLOWED_TOKENS}, got {}",
                self.max_tokens
            )));
        }

        if let Some(raw_url) = self
            .api_base_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            validate_http_url(raw_url)?;
        }

        Ok(())
    }
}

/// Validates a model identifier against URL/path injection characters.
pub fn validate_model_name(model: &str, protocol: ApiProtocol) -> Result<()> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Err(AgentError::Config("model must not be empty".to_string()));
    }
    if trimmed.len() > MAX_MODEL_NAME_LEN {
        return Err(AgentError::Config(format!(
            "model name exceeds {MAX_MODEL_NAME_LEN} characters"
        )));
    }
    if trimmed.contains("..") || trimmed.starts_with('/') || trimmed.ends_with('/') {
        return Err(AgentError::Config(format!(
            "model name contains disallowed path sequence: '{trimmed}'"
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '/'))
    {
        return Err(AgentError::Config(format!(
            "model name contains disallowed characters: '{trimmed}'"
        )));
    }
    if protocol == ApiProtocol::Gemini {
        let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed);
        if stripped.is_empty() || stripped.contains('/') {
            return Err(AgentError::Config(format!(
                "gemini model name must be a single segment (optional 'models/' prefix): '{trimmed}'"
            )));
        }
    }
    Ok(())
}

/// Validates that a URL uses `http://` or `https://` with a clean host and no embedded credentials/query/fragment.
pub fn validate_http_url(raw_url: &str) -> Result<()> {
    let trimmed = raw_url.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AgentError::Config(format!(
            "api_base_url must not contain whitespace or control characters: '{trimmed}'"
        )));
    }
    if trimmed.contains('@') || trimmed.contains('?') || trimmed.contains('#') {
        return Err(AgentError::Config(format!(
            "api_base_url must not contain userinfo (@), query (?), or fragment (#): '{trimmed}'"
        )));
    }

    let rest = strip_http_scheme(trimmed).ok_or_else(|| {
        AgentError::Config(format!(
            "api_base_url must start with http:// or https://, got '{trimmed}'"
        ))
    })?;

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(AgentError::Config(format!(
            "api_base_url has an empty host: '{trimmed}'"
        )));
    }
    Ok(())
}

/// Returns true when a URL's actual host (stripping any userinfo) targets loopback
/// (`localhost`, `127.0.0.1`, `[::1]`).
pub fn is_loopback_url(raw_url: &str) -> bool {
    let Some(rest) = strip_http_scheme(raw_url.trim()) else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("").to_ascii_lowercase();
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or("").to_string()
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

fn strip_http_scheme(url: &str) -> Option<&str> {
    if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        Some(&url[8..])
    } else if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        Some(&url[7..])
    } else {
        None
    }
}

fn parse_bool_flag(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(AgentError::Config(format!(
            "{name} must be a boolean (true/false/1/0/yes/no/on/off), got '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn loads_valid_overrides_and_redacts_api_key_in_debug() {
        let mut vars = BTreeMap::new();
        vars.insert("LEUILD_AGENT_NAME", "worker-alpha");
        vars.insert("LEUILD_WORKSPACE", "workspace-dir");
        vars.insert("LEUILD_MAX_STEPS", "12");
        vars.insert("LEUILD_PROVIDER", "gemini");
        vars.insert("LEUILD_API_BASE_URL", "https://example.invalid/v1beta/");
        vars.insert("LEUILD_API_KEY", "sk-secret-do-not-leak");
        vars.insert("LEUILD_TIMEOUT_SECS", "45");
        vars.insert("LEUILD_MAX_TOKENS", "1024");
        vars.insert("LEUILD_VERBOSE", "true");

        let config = AgentConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("valid config should parse");

        assert_eq!(config.agent_name, "worker-alpha");
        assert_eq!(config.workspace_root, PathBuf::from("workspace-dir"));
        assert_eq!(config.max_steps, 12);
        assert_eq!(config.protocol, ApiProtocol::Gemini);
        assert_eq!(config.model, "gemini-2.5-flash");
        assert_eq!(config.effective_base_url(), "https://example.invalid/v1beta");
        assert_eq!(config.timeout_secs, 45);
        assert_eq!(config.max_tokens, 1024);
        assert!(config.has_api_key());
        assert!(config.verbose);

        let dbg = format!("{config:?}");
        assert!(!dbg.contains("sk-secret-do-not-leak"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn falls_back_to_provider_standard_api_key_even_when_leuild_key_empty() {
        let mut vars = BTreeMap::new();
        vars.insert("LEUILD_PROVIDER", "anthropic");
        vars.insert("LEUILD_API_KEY", "   ");
        vars.insert("ANTHROPIC_API_KEY", "ant-key-123");

        let config = AgentConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("standard key env should load");
        assert_eq!(config.protocol, ApiProtocol::Anthropic);
        assert_eq!(config.model, "claude-sonnet-4-5");
        assert_eq!(config.api_key.as_deref(), Some("ant-key-123"));
    }

    #[test]
    fn rejects_invalid_urls_model_injection_and_userinfo_spoofing() {
        assert!(matches!(
            validate_http_url("ftp://bad.host"),
            Err(AgentError::Config(_))
        ));
        assert!(matches!(
            validate_http_url("http://user:pass@localhost:8080/v1"),
            Err(AgentError::Config(_))
        ));
        assert!(matches!(
            validate_http_url("https://api.openai.com/v1?key=1"),
            Err(AgentError::Config(_))
        ));
        assert!(!is_loopback_url("http://localhost:80@evil.com/v1"));
        assert!(is_loopback_url("HTTP://127.0.0.1:11434/v1"));
        assert!(is_loopback_url("http://[::1]:8080/v1"));

        assert!(validate_model_name("gemini-2.5-flash", ApiProtocol::Gemini).is_ok());
        assert!(validate_model_name("models/gemini-2.5-flash", ApiProtocol::Gemini).is_ok());
        assert!(validate_model_name("../../v1/files?foo=1#", ApiProtocol::Gemini).is_err());
        assert!(validate_model_name("a/b/c", ApiProtocol::Gemini).is_err());
        assert!(validate_model_name("qwen3.5:9b", ApiProtocol::OpenAiCompatible).is_ok());
    }

    #[test]
    fn unvalidated_load_allows_override_before_validate() {
        let mut config = AgentConfig::from_lookup_unvalidated(|k| match k {
            "LEUILD_MAX_STEPS" => Some("0".to_string()),
            _ => None,
        })
        .expect("unvalidated load should preserve parsed value");
        assert_eq!(config.max_steps, 0);

        config.max_steps = 4;
        assert!(config.validate().is_ok());
    }
}

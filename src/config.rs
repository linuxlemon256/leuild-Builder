use std::env;
use std::path::PathBuf;

use crate::error::{AgentError, Result};

/// Default name assigned to the agent instance.
pub const DEFAULT_AGENT_NAME: &str = "leuild-builder";
/// Default maximum number of reasoning/tool steps per task.
pub const DEFAULT_MAX_STEPS: usize = 8;
/// Upper bound on step budget to prevent accidental runaway loops.
pub const MAX_ALLOWED_STEPS: usize = 128;
/// Default offline provider model identifier.
pub const DEFAULT_MODEL: &str = "local-rule-v1";

/// Runtime configuration for [`crate::Agent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub agent_name: String,
    pub workspace_root: PathBuf,
    pub max_steps: usize,
    pub model: String,
    pub verbose: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            agent_name: DEFAULT_AGENT_NAME.to_string(),
            workspace_root: env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_steps: DEFAULT_MAX_STEPS,
            model: DEFAULT_MODEL.to_string(),
            verbose: false,
        }
    }
}

impl AgentConfig {
    /// Loads and validates configuration from process environment variables (`LEUILD_*`).
    pub fn from_env() -> Result<Self> {
        let config = Self::from_env_unvalidated()?;
        config.validate()?;
        Ok(config)
    }

    /// Loads configuration from `LEUILD_*` environment variables without running
    /// final invariant validation, allowing CLI flags to override values first.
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
        let config = Self::from_lookup_unvalidated(lookup)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads configuration using a custom lookup function without running final validation.
    pub fn from_lookup_unvalidated<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_lookup_result_unvalidated(|key| Ok(lookup(key)))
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
            let trimmed = workspace.trim();
            config.workspace_root = PathBuf::from(trimmed);
        }

        if let Some(raw_steps) = lookup("LEUILD_MAX_STEPS")? {
            let parsed = raw_steps.trim().parse::<usize>().map_err(|_| {
                AgentError::Config(format!(
                    "LEUILD_MAX_STEPS must be a positive integer, got '{raw_steps}'"
                ))
            })?;
            config.max_steps = parsed;
        }

        if let Some(model) = lookup("LEUILD_MODEL")? {
            config.model = model.trim().to_string();
        }

        if let Some(raw_verbose) = lookup("LEUILD_VERBOSE")? {
            config.verbose = parse_bool_flag("LEUILD_VERBOSE", &raw_verbose)?;
        }

        Ok(config)
    }

    /// Validates configuration invariants before starting the agent.
    pub fn validate(&self) -> Result<()> {
        if self.agent_name.trim().is_empty() {
            return Err(AgentError::Config(
                "agent_name must not be empty".to_string(),
            ));
        }

        if self.model.trim().is_empty() {
            return Err(AgentError::Config("model must not be empty".to_string()));
        }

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

        Ok(())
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
    fn loads_valid_overrides_from_lookup() {
        let mut vars = BTreeMap::new();
        vars.insert("LEUILD_AGENT_NAME", "worker-alpha");
        vars.insert("LEUILD_WORKSPACE", "workspace-dir");
        vars.insert("LEUILD_MAX_STEPS", "12");
        vars.insert("LEUILD_MODEL", "custom-model");
        vars.insert("LEUILD_VERBOSE", "true");

        let config = AgentConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()))
            .expect("valid config should parse");

        assert_eq!(config.agent_name, "worker-alpha");
        assert_eq!(config.workspace_root, PathBuf::from("workspace-dir"));
        assert_eq!(config.max_steps, 12);
        assert_eq!(config.model, "custom-model");
        assert!(config.verbose);
    }

    #[test]
    fn rejects_invalid_max_steps_booleans_and_blank_workspace() {
        let zero_steps = AgentConfig::from_lookup(|k| match k {
            "LEUILD_MAX_STEPS" => Some("0".to_string()),
            _ => None,
        });
        assert!(matches!(zero_steps, Err(AgentError::Config(_))));

        let over_max = AgentConfig::from_lookup(|k| match k {
            "LEUILD_MAX_STEPS" => Some("129".to_string()),
            _ => None,
        });
        assert!(matches!(over_max, Err(AgentError::Config(_))));

        let bad_bool = AgentConfig::from_lookup(|k| match k {
            "LEUILD_VERBOSE" => Some("maybe".to_string()),
            _ => None,
        });
        assert!(matches!(bad_bool, Err(AgentError::Config(_))));

        let blank_ws = AgentConfig {
            workspace_root: PathBuf::from("   "),
            ..AgentConfig::default()
        };
        assert!(matches!(blank_ws.validate(), Err(AgentError::Config(_))));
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

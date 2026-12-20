use std::fmt;
use std::io;

/// Unified error type for the agent runtime and CLI.
#[derive(Debug)]
pub enum AgentError {
    Config(String),
    InvalidInput(String),
    ToolNotFound(String),
    ToolExecution { tool: String, message: String },
    Provider(String),
    MaxStepsExceeded(usize),
    Cancelled,
    Io(io::Error),
}

/// Convenience result alias used across the crate.
pub type Result<T> = std::result::Result<T, AgentError>;

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::ToolNotFound(name) => write!(f, "tool not found: {name}"),
            Self::ToolExecution { tool, message } => {
                write!(f, "tool '{tool}' failed: {message}")
            }
            Self::Provider(msg) => write!(f, "provider error: {msg}"),
            Self::MaxStepsExceeded(limit) => {
                write!(f, "agent exceeded maximum step budget ({limit})")
            }
            Self::Cancelled => write!(f, "agent run cancelled by user"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for AgentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for AgentError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn formats_errors_clearly() {
        assert_eq!(
            AgentError::ToolNotFound("search".to_string()).to_string(),
            "tool not found: search"
        );
        assert_eq!(
            AgentError::MaxStepsExceeded(4).to_string(),
            "agent exceeded maximum step budget (4)"
        );
        let io_err = AgentError::from(io::Error::new(io::ErrorKind::NotFound, "missing"));
        assert!(io_err.source().is_some());
    }
}

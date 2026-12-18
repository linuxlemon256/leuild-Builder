//! Core library for `leuild-builder`, a Rust working-agent desktop application and CLI.

pub mod agent;
pub mod cli;
pub mod config;
pub mod error;
#[cfg(feature = "gui")]
pub mod gui;
pub mod provider;
pub mod tools;

pub use agent::{Agent, RunReport, StepRecord};
pub use config::AgentConfig;
pub use error::{AgentError, Result};
pub use provider::{AgentAction, LocalRuleProvider, Message, Provider, ProviderRequest, Role};
pub use tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolRegistry, ToolSpec};

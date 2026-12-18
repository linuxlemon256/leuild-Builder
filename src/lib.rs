//! Core library for `leuild-builder`, a zero-dependency Rust working-agent skeleton.

pub mod agent;
pub mod cli;
pub mod config;
pub mod error;
pub mod provider;
pub mod tools;

pub use agent::{Agent, RunReport, StepRecord};
pub use config::AgentConfig;
pub use error::{AgentError, Result};
pub use provider::{AgentAction, LocalRuleProvider, Message, Provider, ProviderRequest, Role};
pub use tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolRegistry, ToolSpec};

//! Core library for `leuild-builder`, a Rust working-agent desktop application, CLI, and HTTP API.

pub mod agent;
pub mod cli;
pub mod config;
pub mod error;
#[cfg(feature = "gui")]
pub mod gui;
pub mod llm;
pub mod provider;
pub mod server;
pub mod tools;

pub use agent::{Agent, RunReport, StepRecord};
pub use config::{AgentConfig, ApiProtocol};
pub use error::{AgentError, Result};
pub use llm::{DynamicProvider, HttpLlmProvider};
pub use provider::{AgentAction, LocalRuleProvider, Message, Provider, ProviderRequest, Role};
pub use server::{ServerConfig, ServerHandle, start_server};
pub use tools::{Tool, ToolContext, ToolInput, ToolOutput, ToolRegistry, ToolSpec};

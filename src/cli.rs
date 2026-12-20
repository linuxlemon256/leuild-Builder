use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use crate::agent::Agent;
use crate::config::{AgentConfig, ApiProtocol, DEFAULT_SERVER_BIND, MAX_ALLOWED_STEPS};
use crate::error::{AgentError, Result};
use crate::llm::DynamicProvider;
use crate::server::{ServerConfig, start_server};
use crate::tools::ToolRegistry;

/// Parsed CLI command variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run {
        task: String,
        workspace: Option<PathBuf>,
        max_steps: Option<usize>,
        provider: Option<ApiProtocol>,
        base_url: Option<String>,
        model: Option<String>,
        verbose: bool,
    },
    Serve {
        bind: Option<String>,
        auth_token: Option<String>,
        workspace: Option<PathBuf>,
        max_steps: Option<usize>,
        provider: Option<ApiProtocol>,
        base_url: Option<String>,
        model: Option<String>,
    },
    Tools,
    Doctor,
    Version,
    Help,
}

impl Command {
    /// Returns whether executing this command requires loading runtime `LEUILD_*` configuration.
    pub fn requires_config(&self) -> bool {
        matches!(self, Self::Run { .. } | Self::Serve { .. } | Self::Doctor)
    }
}

/// Parses command-line arguments (including argv[0] binary name).
pub fn parse_args<I, S>(args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let items: Vec<String> = args.into_iter().map(Into::into).collect();
    let Some(subcommand) = items.get(1).map(String::as_str) else {
        return Ok(Command::Help);
    };

    match subcommand {
        "help" | "-h" | "--help" => Ok(Command::Help),
        "version" | "-V" | "--version" => {
            if items.len() > 2 {
                if matches!(items[2].as_str(), "-h" | "--help") && items.len() == 3 {
                    return Ok(Command::Help);
                }
                return Err(AgentError::InvalidInput(
                    "`version` does not accept extra arguments".to_string(),
                ));
            }
            Ok(Command::Version)
        }
        "tools" => {
            if items.len() > 2 {
                if matches!(items[2].as_str(), "-h" | "--help") && items.len() == 3 {
                    return Ok(Command::Help);
                }
                return Err(AgentError::InvalidInput(
                    "`tools` does not accept extra arguments".to_string(),
                ));
            }
            Ok(Command::Tools)
        }
        "doctor" => {
            if items.len() > 2 {
                if matches!(items[2].as_str(), "-h" | "--help") && items.len() == 3 {
                    return Ok(Command::Help);
                }
                return Err(AgentError::InvalidInput(
                    "`doctor` does not accept extra arguments".to_string(),
                ));
            }
            Ok(Command::Doctor)
        }
        "run" => parse_run_args(&items[2..]),
        "serve" => parse_serve_args(&items[2..]),
        other => Err(AgentError::InvalidInput(format!(
            "unknown subcommand '{other}'. Run `leuild-builder-cli help` for usage."
        ))),
    }
}

fn parse_run_args(args: &[String]) -> Result<Command> {
    let mut workspace = None;
    let mut max_steps = None;
    let mut provider = None;
    let mut base_url = None;
    let mut model = None;
    let mut verbose = false;
    let mut task_parts = Vec::new();
    let mut idx = 0;
    let mut passthrough = false;

    while idx < args.len() {
        let arg = &args[idx];
        if passthrough {
            task_parts.push(arg.clone());
            idx += 1;
            continue;
        }

        match arg.as_str() {
            "--" => {
                passthrough = true;
                idx += 1;
            }
            "-h" | "--help" => return Ok(Command::Help),
            "-v" | "--verbose" => {
                verbose = true;
                idx += 1;
            }
            "--workspace" => {
                let value = next_non_empty(args, idx, "--workspace")?;
                workspace = Some(PathBuf::from(value));
                idx += 2;
            }
            "--max-steps" => {
                max_steps = Some(parse_steps_arg(args, idx)?);
                idx += 2;
            }
            "--provider" => {
                let raw = next_non_empty(args, idx, "--provider")?;
                let parsed = ApiProtocol::parse(&raw).ok_or_else(|| {
                    AgentError::InvalidInput(format!(
                        "--provider must be one of local-rule/openai/gemini/anthropic, got '{raw}'"
                    ))
                })?;
                provider = Some(parsed);
                idx += 2;
            }
            "--base-url" => {
                base_url = Some(next_non_empty(args, idx, "--base-url")?);
                idx += 2;
            }
            "--model" => {
                model = Some(next_non_empty(args, idx, "--model")?);
                idx += 2;
            }
            unknown if unknown.starts_with('-') => {
                return Err(AgentError::InvalidInput(format!(
                    "unknown flag for `run`: '{unknown}'"
                )));
            }
            _ => {
                task_parts.push(arg.clone());
                idx += 1;
            }
        }
    }

    let task = task_parts.join(" ").trim().to_string();
    if task.is_empty() {
        return Err(AgentError::InvalidInput(
            "`run` requires a non-empty task prompt".to_string(),
        ));
    }

    Ok(Command::Run {
        task,
        workspace,
        max_steps,
        provider,
        base_url,
        model,
        verbose,
    })
}

fn parse_serve_args(args: &[String]) -> Result<Command> {
    let mut bind = None;
    let mut host = None;
    let mut port: Option<u16> = None;
    let mut auth_token = None;
    let mut workspace = None;
    let mut max_steps = None;
    let mut provider = None;
    let mut base_url = None;
    let mut model = None;
    let mut idx = 0;

    while idx < args.len() {
        match args[idx].as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--bind" => {
                bind = Some(next_non_empty(args, idx, "--bind")?);
                idx += 2;
            }
            "--host" => {
                host = Some(next_non_empty(args, idx, "--host")?);
                idx += 2;
            }
            "--port" => {
                let raw = next_non_empty(args, idx, "--port")?;
                let parsed = raw.parse::<u16>().map_err(|_| {
                    AgentError::InvalidInput(format!("--port must be 1..=65535, got '{raw}'"))
                })?;
                if parsed == 0 {
                    return Err(AgentError::InvalidInput(
                        "--port must be between 1 and 65535".to_string(),
                    ));
                }
                port = Some(parsed);
                idx += 2;
            }
            "--auth-token" => {
                auth_token = Some(next_non_empty(args, idx, "--auth-token")?);
                idx += 2;
            }
            "--workspace" => {
                workspace = Some(PathBuf::from(next_non_empty(args, idx, "--workspace")?));
                idx += 2;
            }
            "--max-steps" => {
                max_steps = Some(parse_steps_arg(args, idx)?);
                idx += 2;
            }
            "--provider" => {
                let raw = next_non_empty(args, idx, "--provider")?;
                let parsed = ApiProtocol::parse(&raw).ok_or_else(|| {
                    AgentError::InvalidInput(format!(
                        "--provider must be one of local-rule/openai/gemini/anthropic, got '{raw}'"
                    ))
                })?;
                provider = Some(parsed);
                idx += 2;
            }
            "--base-url" => {
                base_url = Some(next_non_empty(args, idx, "--base-url")?);
                idx += 2;
            }
            "--model" => {
                model = Some(next_non_empty(args, idx, "--model")?);
                idx += 2;
            }
            other => {
                return Err(AgentError::InvalidInput(format!(
                    "unknown argument for `serve`: '{other}'"
                )));
            }
        }
    }

    if bind.is_some() && (host.is_some() || port.is_some()) {
        return Err(AgentError::InvalidInput(
            "use either --bind or --host/--port, not both".to_string(),
        ));
    }

    let resolved_bind = if let Some(b) = bind {
        Some(b)
    } else if host.is_some() || port.is_some() {
        let h = host.unwrap_or_else(|| "127.0.0.1".to_string());
        let p = port.unwrap_or(8787);
        let formatted_host = if h.contains(':') && !h.starts_with('[') {
            format!("[{h}]")
        } else {
            h
        };
        Some(format!("{formatted_host}:{p}"))
    } else {
        None
    };

    Ok(Command::Serve {
        bind: resolved_bind,
        auth_token,
        workspace,
        max_steps,
        provider,
        base_url,
        model,
    })
}

fn next_non_empty(args: &[String], idx: usize, flag: &str) -> Result<String> {
    let value = args
        .get(idx + 1)
        .ok_or_else(|| AgentError::InvalidInput(format!("{flag} requires a value")))?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AgentError::InvalidInput(format!(
            "{flag} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn parse_steps_arg(args: &[String], idx: usize) -> Result<usize> {
    let raw = next_non_empty(args, idx, "--max-steps")?;
    let parsed = raw.parse::<usize>().map_err(|_| {
        AgentError::InvalidInput(format!(
            "--max-steps must be a positive integer, got '{raw}'"
        ))
    })?;
    if parsed == 0 || parsed > MAX_ALLOWED_STEPS {
        return Err(AgentError::InvalidInput(format!(
            "--max-steps must be between 1 and {MAX_ALLOWED_STEPS}, got {parsed}"
        )));
    }
    Ok(parsed)
}

fn apply_provider_overrides(
    config: &mut AgentConfig,
    provider: Option<ApiProtocol>,
    base_url: Option<String>,
    model: Option<String>,
) -> Result<()> {
    if let Some(proto) = provider {
        let prev_default = config.protocol.default_model();
        config.protocol = proto;
        if model.is_none() && config.model == prev_default {
            config.model = proto.default_model().to_string();
        }
    }
    if let Some(url) = base_url {
        config.api_base_url = Some(url);
    }
    if let Some(m) = model {
        config.model = m;
    }
    config.apply_standard_key_fallback_env()?;
    Ok(())
}

/// Executes a parsed [`Command`] and writes human-readable output to `out`.
pub fn dispatch(command: Command, mut config: AgentConfig, out: &mut dyn Write) -> Result<()> {
    match command {
        Command::Help => {
            writeln!(out, "{}", usage_text())?;
            Ok(())
        }
        Command::Version => {
            writeln!(
                out,
                "{} {}",
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION")
            )?;
            Ok(())
        }
        Command::Tools => {
            let registry = ToolRegistry::with_defaults();
            writeln!(out, "Registered tools ({}):", registry.len())?;
            for spec in registry.specs() {
                writeln!(
                    out,
                    "- {} [{}]: {}",
                    spec.name,
                    spec.safety.as_str(),
                    spec.description
                )?;
            }
            Ok(())
        }
        Command::Doctor => {
            config.apply_standard_key_fallback_env()?;
            config.validate()?;
            let registry = ToolRegistry::with_defaults();
            let exists = config.workspace_root.exists();
            let is_dir = config.workspace_root.is_dir();
            let status = if is_dir {
                "ok"
            } else if exists {
                "not a directory"
            } else {
                "missing"
            };
            let base_url_display = if config.protocol.is_remote() {
                config.effective_base_url()
            } else {
                "(offline)".to_string()
            };
            let key_display = if config.has_api_key() {
                "configured"
            } else {
                "unset"
            };

            writeln!(out, "leuild-builder doctor")?;
            writeln!(out, "  agent_name: {}", config.agent_name)?;
            writeln!(out, "  provider:   {}", config.protocol.as_str())?;
            writeln!(out, "  api_base:   {base_url_display}")?;
            writeln!(out, "  api_key:    {key_display}")?;
            writeln!(out, "  model:      {}", config.model)?;
            writeln!(out, "  mode:       {}", config.permission_mode.as_str())?;
            writeln!(out, "  max_steps:  {}", config.max_steps)?;
            writeln!(out, "  verbose:    {}", config.verbose)?;
            writeln!(out, "  tools:      {}", registry.len())?;
            writeln!(
                out,
                "  workspace:  {} ({status})",
                config.workspace_root.display()
            )?;

            if !exists {
                return Err(AgentError::Config(format!(
                    "workspace directory does not exist: {}",
                    config.workspace_root.display()
                )));
            }
            if !is_dir {
                return Err(AgentError::Config(format!(
                    "workspace path is not a directory: {}",
                    config.workspace_root.display()
                )));
            }
            Ok(())
        }
        Command::Run {
            task,
            workspace,
            max_steps,
            provider,
            base_url,
            model,
            verbose,
        } => {
            if let Some(dir) = workspace {
                config.workspace_root = dir;
            }
            if let Some(limit) = max_steps {
                config.max_steps = limit;
            }
            if verbose {
                config.verbose = true;
            }
            apply_provider_overrides(&mut config, provider, base_url, model)?;

            let show_trace = config.verbose;
            let dyn_provider = DynamicProvider::from_config(&config)?;
            let agent = Agent::new(config, dyn_provider, ToolRegistry::with_defaults())?;
            let report = agent.run(&task)?;

            if show_trace {
                for step in &report.steps {
                    writeln!(out, "[step {}] {}", step.step, step.action)?;
                }
            }
            writeln!(out, "{}", report.final_answer)?;
            Ok(())
        }
        Command::Serve {
            bind,
            auth_token,
            workspace,
            max_steps,
            provider,
            base_url,
            model,
        } => {
            if let Some(dir) = workspace {
                config.workspace_root = dir;
            }
            if let Some(limit) = max_steps {
                config.max_steps = limit;
            }
            apply_provider_overrides(&mut config, provider, base_url, model)?;

            let bind_addr = bind
                .or_else(|| {
                    env::var("LEUILD_SERVER_BIND")
                        .ok()
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or_else(|| DEFAULT_SERVER_BIND.to_string());

            let resolved_token = auth_token.or_else(|| {
                env::var("LEUILD_SERVER_TOKEN")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            });

            let auth_enabled = resolved_token.is_some();
            let provider_name = config.protocol.as_str().to_string();
            let model_name = config.model.clone();
            let handle = start_server(ServerConfig {
                bind_addr,
                auth_token: resolved_token,
                agent_config: config,
            })?;

            writeln!(out, "leuild-builder API server listening on {}", handle.base_url())?;
            writeln!(out, "  provider: {provider_name} / {model_name}")?;
            writeln!(
                out,
                "  auth:     {}",
                if auth_enabled { "bearer token enabled" } else { "disabled (loopback default)" }
            )?;
            writeln!(out, "  routes:   GET /health, GET /tools, GET /v1/config, POST /run")?;
            writeln!(out, "Press Ctrl+C to stop.")?;
            out.flush()?;

            while handle.is_running() {
                thread::sleep(Duration::from_millis(250));
            }
            Ok(())
        }
    }
}

pub fn usage_text() -> &'static str {
    "\
leuild-builder-cli - terminal CLI and local API server for leuild-Builder

USAGE:
  leuild-builder-cli <COMMAND> [OPTIONS]

COMMANDS:
  run [OPTIONS] <TASK>   Run the agent loop on a task prompt
  serve [OPTIONS]        Start the local HTTP/1.1 JSON API server
  tools                  List built-in tools
  doctor                 Validate runtime configuration and workspace
  version                Print crate version
  help                   Show this help message

RUN OPTIONS:
  --workspace <PATH>     Override workspace root for this run
  --max-steps <N>        Override maximum agent loop steps (1..=128)
  --provider <NAME>      local-rule | openai | gemini | anthropic
  --base-url <URL>       Override remote API base URL
  --model <MODEL>        Override model identifier
  -v, --verbose          Print step trace before the final answer
  --                     Treat remaining arguments verbatim as the task

SERVE OPTIONS:
  --bind <HOST:PORT>     Listen address (default: 127.0.0.1:8787)
  --host <HOST>          Listen host (default: 127.0.0.1)
  --port <PORT>          Listen port (default: 8787)
  --auth-token <TOKEN>   Require Authorization: Bearer <TOKEN> (or LEUILD_SERVER_TOKEN)
  --workspace <PATH>     Workspace root served by POST /run
  --provider <NAME>      local-rule | openai | gemini | anthropic
  --base-url <URL>       Remote API base URL
  --model <MODEL>        Model identifier

STARTER DIRECTIVES (LocalRuleProvider):
  /workspace             Inspect top-level workspace entries
  /read <RELATIVE_PATH>  Read a UTF-8 file inside the workspace
  /echo <TEXT>           Echo text through the tool registry"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_and_serve_options() {
        let cmd = parse_args([
            "leuild-builder-cli",
            "run",
            "--workspace",
            "repo",
            "--max-steps",
            " 5 ",
            "--provider",
            "openai",
            "--base-url",
            "http://127.0.0.1:11434/v1",
            "--model",
            "qwen3.5:9b",
            "--verbose",
            "--",
            "/read",
            "Cargo.toml",
        ])
        .expect("run args should parse");

        assert_eq!(
            cmd,
            Command::Run {
                task: "/read Cargo.toml".to_string(),
                workspace: Some(PathBuf::from("repo")),
                max_steps: Some(5),
                provider: Some(ApiProtocol::OpenAiCompatible),
                base_url: Some("http://127.0.0.1:11434/v1".to_string()),
                model: Some("qwen3.5:9b".to_string()),
                verbose: true,
            }
        );

        let serve_ipv6 = parse_args([
            "leuild-builder-cli",
            "serve",
            "--host",
            "::1",
            "--port",
            "9090",
            "--provider",
            "gemini",
        ])
        .expect("serve ipv6 args should parse");
        assert_eq!(
            serve_ipv6,
            Command::Serve {
                bind: Some("[::1]:9090".to_string()),
                auth_token: None,
                workspace: None,
                max_steps: None,
                provider: Some(ApiProtocol::Gemini),
                base_url: None,
                model: None,
            }
        );
    }

    #[test]
    fn rejects_invalid_subcommands_and_flags() {
        assert!(matches!(
            parse_args(["leuild-builder-cli", "unknown"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder-cli", "run", "--verbose"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder-cli", "run", "--max-steps", "0", "hi"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder-cli", "run", "--workspace", "   ", "hi"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder-cli", "serve", "--bind", "127.0.0.1:8787", "--port", "9000"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert_eq!(
            parse_args(["leuild-builder-cli", "doctor", "--help"]).expect("help flag on doctor"),
            Command::Help
        );
    }
}

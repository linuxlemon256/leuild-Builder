use std::io::Write;
use std::path::PathBuf;

use crate::agent::Agent;
use crate::config::{AgentConfig, MAX_ALLOWED_STEPS};
use crate::error::{AgentError, Result};
use crate::provider::{LocalRuleProvider, Provider};
use crate::tools::ToolRegistry;

/// Parsed CLI command variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Run {
        task: String,
        workspace: Option<PathBuf>,
        max_steps: Option<usize>,
        verbose: bool,
    },
    Tools,
    Doctor,
    Version,
    Help,
}

impl Command {
    /// Returns whether executing this command requires loading runtime `LEUILD_*` configuration.
    pub fn requires_config(&self) -> bool {
        matches!(self, Self::Run { .. } | Self::Doctor)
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
        other => Err(AgentError::InvalidInput(format!(
            "unknown subcommand '{other}'. Run `leuild-builder-cli help` for usage."
        ))),
    }
}

fn parse_run_args(args: &[String]) -> Result<Command> {
    let mut workspace = None;
    let mut max_steps = None;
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
                let value = args.get(idx + 1).ok_or_else(|| {
                    AgentError::InvalidInput("--workspace requires a directory path".to_string())
                })?;
                if value.trim().is_empty() {
                    return Err(AgentError::InvalidInput(
                        "--workspace must not be empty".to_string(),
                    ));
                }
                workspace = Some(PathBuf::from(value.trim()));
                idx += 2;
            }
            "--max-steps" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    AgentError::InvalidInput("--max-steps requires a positive integer".to_string())
                })?;
                let parsed = raw.trim().parse::<usize>().map_err(|_| {
                    AgentError::InvalidInput(format!(
                        "--max-steps must be a positive integer, got '{raw}'"
                    ))
                })?;
                if parsed == 0 || parsed > MAX_ALLOWED_STEPS {
                    return Err(AgentError::InvalidInput(format!(
                        "--max-steps must be between 1 and {MAX_ALLOWED_STEPS}, got {parsed}"
                    )));
                }
                max_steps = Some(parsed);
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
        verbose,
    })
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
                writeln!(out, "- {}: {}", spec.name, spec.description)?;
            }
            Ok(())
        }
        Command::Doctor => {
            config.validate()?;
            let registry = ToolRegistry::with_defaults();
            let provider = LocalRuleProvider;
            let exists = config.workspace_root.exists();
            let is_dir = config.workspace_root.is_dir();
            let status = if is_dir {
                "ok"
            } else if exists {
                "not a directory"
            } else {
                "missing"
            };

            writeln!(out, "leuild-builder doctor")?;
            writeln!(out, "  agent_name: {}", config.agent_name)?;
            writeln!(out, "  provider:   {}", provider.name())?;
            writeln!(out, "  model:      {}", config.model)?;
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

            let show_trace = config.verbose;
            let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())?;
            let report = agent.run(&task)?;

            if show_trace {
                for step in &report.steps {
                    writeln!(out, "[step {}] {}", step.step, step.action)?;
                }
            }
            writeln!(out, "{}", report.final_answer)?;
            Ok(())
        }
    }
}

pub fn usage_text() -> &'static str {
    "\
leuild-builder-cli - terminal CLI for the leuild-Builder Rust working agent

USAGE:
  leuild-builder-cli <COMMAND> [OPTIONS]

COMMANDS:
  run [OPTIONS] <TASK>   Run the agent loop on a task prompt
  tools                  List built-in tools
  doctor                 Validate runtime configuration and workspace
  version                Print crate version
  help                   Show this help message

RUN OPTIONS:
  --workspace <PATH>     Override workspace root for this run
  --max-steps <N>        Override maximum agent loop steps (1..=128)
  -v, --verbose          Print step trace before the final answer
  --                     Treat remaining arguments verbatim as the task

STARTER DIRECTIVES (LocalRuleProvider):
  /workspace             Inspect top-level workspace entries
  /read <RELATIVE_PATH>  Read a UTF-8 file inside the workspace
  /echo <TEXT>           Echo text through the tool registry"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_options_and_task() {
        let cmd = parse_args([
            "leuild-builder",
            "run",
            "--workspace",
            "repo",
            "--max-steps",
            " 5 ",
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
                verbose: true,
            }
        );
    }

    #[test]
    fn rejects_invalid_subcommands_and_flags() {
        assert!(matches!(
            parse_args(["leuild-builder", "unknown"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder", "run", "--verbose"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder", "run", "--max-steps", "0", "hi"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert!(matches!(
            parse_args(["leuild-builder", "run", "--workspace", "   ", "hi"]),
            Err(AgentError::InvalidInput(_))
        ));
        assert_eq!(
            parse_args(["leuild-builder", "doctor", "--help"]).expect("help flag on doctor"),
            Command::Help
        );
    }
}

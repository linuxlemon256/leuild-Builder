use std::env;
use std::io;
use std::process::ExitCode;

use leuild_builder::{AgentConfig, cli};

fn main() -> ExitCode {
    let mut stdout = io::stdout().lock();
    match run(&mut stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(out: &mut dyn io::Write) -> leuild_builder::Result<()> {
    let command = cli::parse_args(env::args())?;
    let config = if command.requires_config() {
        AgentConfig::from_env_unvalidated()?
    } else {
        AgentConfig::default()
    };
    cli::dispatch(command, config, out)
}

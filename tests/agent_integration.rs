use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicUsize, Ordering};

use leuild_builder::tools::MAX_READ_BYTES;
use leuild_builder::{
    Agent, AgentAction, AgentConfig, AgentError, LocalRuleProvider, Provider, ProviderRequest,
    Result, ToolInput, ToolRegistry, cli,
};

static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "leuild-builder-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("should create temporary test directory");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct LoopingProvider;

impl Provider for LoopingProvider {
    fn name(&self) -> &str {
        "looping-mock"
    }

    fn next_action(&self, _request: &ProviderRequest<'_>) -> Result<AgentAction> {
        Ok(AgentAction::CallTool {
            name: "echo".to_string(),
            input: ToolInput::from_raw("tick").with_arg("text", "tick"),
        })
    }
}

#[test]
fn workspace_info_and_read_file_end_to_end() {
    let temp = TempDir::new("e2e");
    fs::write(temp.path().join("notes.txt"), "hello from workspace")
        .expect("should write sample note");

    let config = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");

    let ws_report = agent
        .run("/workspace")
        .expect("workspace inspection should succeed");
    assert_eq!(ws_report.steps.len(), 2);
    assert_eq!(ws_report.steps[0].action, "call_tool:workspace_info");
    assert!(ws_report.final_answer.contains("[file] notes.txt"));

    let read_report = agent
        .run("/read notes.txt")
        .expect("confined read_file should succeed");
    assert_eq!(read_report.steps.len(), 2);
    assert_eq!(read_report.steps[0].action, "call_tool:read_file");
    assert!(read_report.final_answer.contains("hello from workspace"));
}

#[test]
fn read_file_rejects_traversal_absolute_missing_oracle_and_file_workspace() {
    let sandbox = TempDir::new("escape");
    let workspace = sandbox.path().join("workspace");
    fs::create_dir_all(&workspace).expect("should create inner workspace");
    let secret = sandbox.path().join("secret.txt");
    fs::write(&secret, "top-secret").expect("should write outside file");
    let inside = workspace.join("ok.txt");
    fs::write(&inside, "allowed").expect("should write inside file");

    let config = AgentConfig {
        workspace_root: workspace,
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");

    // Existing outside file and non-existent outside file must both be rejected
    // with the same confinement error so existence outside workspace is not leaked.
    for path in ["../secret.txt", "../definitely_does_not_exist_999.txt"] {
        match agent.run(&format!("/read {path}")) {
            Err(AgentError::ToolExecution { tool, message }) => {
                assert_eq!(tool, "read_file");
                assert!(
                    message.contains("escapes workspace root"),
                    "unexpected message for {path}: {message}"
                );
            }
            other => panic!("expected confined path error for {path}, got {other:?}"),
        }
    }

    let abs_task = format!("/read {}", secret.display());
    match agent.run(&abs_task) {
        Err(AgentError::ToolExecution { tool, message }) => {
            assert_eq!(tool, "read_file");
            assert!(message.contains("escapes workspace root"));
        }
        other => panic!("expected absolute path denial, got {other:?}"),
    }

    // Non-directory workspace_root must be rejected by read_file as well as doctor.
    let file_ws_config = AgentConfig {
        workspace_root: inside,
        ..AgentConfig::default()
    };
    let file_ws_agent = Agent::new(
        file_ws_config.clone(),
        LocalRuleProvider,
        ToolRegistry::with_defaults(),
    )
    .expect("config struct validates path presence");
    match file_ws_agent.run("/read .") {
        Err(AgentError::ToolExecution { tool, message }) => {
            assert_eq!(tool, "read_file");
            assert!(message.contains("not a directory"));
        }
        other => panic!("expected not-a-directory error, got {other:?}"),
    }

    let mut doctor_out = Vec::new();
    let doctor_err = cli::dispatch(cli::Command::Doctor, file_ws_config, &mut doctor_out);
    assert!(matches!(doctor_err, Err(AgentError::Config(msg)) if msg.contains("not a directory")));
    let doctor_text = String::from_utf8(doctor_out).expect("utf8 output");
    assert!(doctor_text.contains("(not a directory)"));
}

#[test]
fn read_file_enforces_size_limit_and_utf8_and_workspace_truncates() {
    let temp = TempDir::new("limits");
    let exact_limit = "a".repeat(MAX_READ_BYTES as usize);
    let over_limit = "a".repeat(MAX_READ_BYTES as usize + 1);
    fs::write(temp.path().join("exact.txt"), &exact_limit).expect("write exact file");
    fs::write(temp.path().join("over.txt"), &over_limit).expect("write oversized file");
    fs::write(temp.path().join("binary.bin"), [0xFF, 0xFE, 0x00, 0x80]).expect("write binary file");

    for idx in 0..55 {
        fs::write(temp.path().join(format!("item-{idx:02}.txt")), "x")
            .expect("write entry for truncation");
    }

    let config = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");

    let exact_ok = agent
        .run("/read exact.txt")
        .expect("file at exact limit should succeed");
    assert!(exact_ok.final_answer.len() >= MAX_READ_BYTES as usize);

    assert!(matches!(
        agent.run("/read over.txt"),
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "read_file" && message.contains("read limit")
    ));

    assert!(matches!(
        agent.run("/read binary.bin"),
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "read_file" && message.contains("UTF-8")
    ));

    let ws_report = agent
        .run("/workspace")
        .expect("workspace_info should truncate cleanly");
    assert!(ws_report.final_answer.contains("entries: 58"));
    assert!(ws_report.final_answer.contains("truncated (8 additional entries omitted)"));
}

#[cfg(windows)]
#[test]
fn read_file_rejects_ntfs_junction_escaping_workspace() {
    let sandbox = TempDir::new("junction");
    let workspace = sandbox.path().join("workspace");
    let outside = sandbox.path().join("outside");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&outside).expect("create outside dir");
    fs::write(outside.join("secret.txt"), "junction-secret").expect("write outside secret");

    let link_dir = workspace.join("linked_outside");
    let status = ProcessCommand::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link_dir.to_string_lossy(),
            &outside.to_string_lossy(),
        ])
        .status()
        .expect("mklink should invoke");
    assert!(status.success(), "mklink /J should succeed on Windows");

    let config = AgentConfig {
        workspace_root: workspace,
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");

    let res = agent.run("/read linked_outside/secret.txt");
    let _ = fs::remove_dir(&link_dir);

    match res {
        Err(AgentError::ToolExecution { tool, message }) => {
            assert_eq!(tool, "read_file");
            assert!(message.contains("escapes workspace root"));
        }
        other => panic!("expected junction escape denial, got {other:?}"),
    }
}

#[test]
fn agent_enforces_max_steps_budget() {
    let config = AgentConfig {
        max_steps: 3,
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LoopingProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");

    let result = agent.run("loop forever");
    assert!(matches!(result, Err(AgentError::MaxStepsExceeded(3))));
}

#[test]
fn cli_dispatch_supports_tools_doctor_version_and_run() {
    let temp = TempDir::new("cli");
    fs::write(temp.path().join("hello.txt"), "agent-ok").expect("should write hello.txt");

    let config = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        ..AgentConfig::default()
    };

    let mut tools_out = Vec::new();
    cli::dispatch(cli::Command::Tools, config.clone(), &mut tools_out)
        .expect("tools command should succeed");
    let tools_text = String::from_utf8(tools_out).expect("utf8 output");
    assert!(tools_text.contains("workspace_info"));
    assert!(tools_text.contains("read_file"));

    let mut doctor_out = Vec::new();
    cli::dispatch(cli::Command::Doctor, config.clone(), &mut doctor_out)
        .expect("doctor command should succeed");
    let doctor_text = String::from_utf8(doctor_out).expect("utf8 output");
    assert!(doctor_text.contains("provider:   local-rule"));
    assert!(doctor_text.contains("(ok)"));

    let mut version_out = Vec::new();
    cli::dispatch(cli::Command::Version, config.clone(), &mut version_out)
        .expect("version command should succeed");
    let version_text = String::from_utf8(version_out).expect("utf8 output");
    assert!(version_text.contains(concat!("leuild-builder ", env!("CARGO_PKG_VERSION"))));

    let mut run_out = Vec::new();
    let run_cmd = cli::parse_args([
        "leuild-builder",
        "run",
        "--verbose",
        "--",
        "/read",
        "hello.txt",
    ])
    .expect("run command should parse");
    cli::dispatch(run_cmd, config, &mut run_out).expect("run command should succeed");
    let run_text = String::from_utf8(run_out).expect("utf8 output");
    assert!(run_text.contains("[step 1] call_tool:read_file"));
    assert!(run_text.contains("[step 2] final_answer"));
    assert!(run_text.contains("agent-ok"));
}

#[test]
fn binary_handles_invalid_env_for_help_tools_override_and_doctor() {
    let bin = env!("CARGO_BIN_EXE_leuild-builder-cli");

    for sub in ["--help", "--version", "tools"] {
        let output = ProcessCommand::new(bin)
            .env("LEUILD_MAX_STEPS", "0")
            .arg(sub)
            .output()
            .expect("binary should run");
        assert!(
            output.status.success(),
            "`{sub}` should succeed even with invalid LEUILD_MAX_STEPS=0, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let override_run = ProcessCommand::new(bin)
        .env("LEUILD_MAX_STEPS", "0")
        .args(["run", "--max-steps", "4", "/echo env-overridden"])
        .output()
        .expect("binary should run with flag override");
    assert!(
        override_run.status.success(),
        "CLI --max-steps should override invalid LEUILD_MAX_STEPS=0, stderr: {}",
        String::from_utf8_lossy(&override_run.stderr)
    );
    assert!(String::from_utf8_lossy(&override_run.stdout).contains("env-overridden"));

    let bad_doctor = ProcessCommand::new(bin)
        .env("LEUILD_MAX_STEPS", "0")
        .arg("doctor")
        .output()
        .expect("binary should execute doctor");
    assert!(!bad_doctor.status.success());
    assert!(String::from_utf8_lossy(&bad_doctor.stderr).contains("max_steps must be between"));
}

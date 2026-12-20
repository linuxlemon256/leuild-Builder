use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use leuild_builder::tools::MAX_READ_BYTES;
use leuild_builder::{
    Agent, AgentAction, AgentConfig, AgentError, ApiProtocol, ApprovalDecision, ApprovalRequest,
    DynamicProvider, LocalRuleProvider, PermissionMode, Provider, ProviderRequest, Result,
    RunHooks, ServerConfig, SessionApprovals, ToolCall, ToolContext, ToolInput, ToolRegistry, cli,
    start_server,
};
use serde_json::{Value, json};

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
        Ok(AgentAction::single_tool_call(ToolCall::new(
            "echo",
            json!({ "text": "tick" }),
        )))
    }
}

fn spawn_mock_llm_server(
    expected_turns: usize,
    handler: impl Fn(usize, &str, &BTreeMap<String, String>, &Value) -> Value + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock LLM server");
    let addr = listener.local_addr().expect("mock addr");
    let handle = thread::spawn(move || {
        for turn in 0..expected_turns {
            let (mut stream, _) = listener.accept().expect("accept mock request");
            let mut reader = BufReader::new(&mut stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).expect("read request line");
            let target = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();

            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read header");
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }

            let len: usize = headers
                .get("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body_buf = vec![0u8; len];
            if len > 0 {
                reader.read_exact(&mut body_buf).expect("read body");
            }
            let body_json: Value = serde_json::from_slice(&body_buf).expect("valid request JSON");
            let resp_json = handler(turn, &target, &headers, &body_json);
            let resp_bytes = serde_json::to_vec(&resp_json).expect("serialize mock response");
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_bytes.len()
            );
            stream.write_all(http.as_bytes()).expect("write mock head");
            stream.write_all(&resp_bytes).expect("write mock body");
            stream.flush().expect("flush mock");
        }
    });
    (format!("http://{addr}"), handle)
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

    let registry = ToolRegistry::with_defaults();
    let ctx = ToolContext::new(&workspace);

    for path in ["../secret.txt", "../definitely_does_not_exist_999.txt"] {
        match registry.execute("read_file", &ToolInput::from_json_value(&json!({"path": path})), &ctx) {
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

    // Through Agent::run, recoverable tool error is reported cleanly without leaking secret contents.
    let config = AgentConfig {
        workspace_root: workspace,
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");
    let escaped_report = agent
        .run(&format!("/read {}", secret.display()))
        .expect("recoverable error should return report");
    assert!(escaped_report.steps[0].is_error);
    assert!(escaped_report.final_answer.contains("escapes workspace root"));
    assert!(!escaped_report.final_answer.contains("top-secret"));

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
    let file_ws_report = file_ws_agent
        .run("/read .")
        .expect("recoverable error should return report");
    assert!(file_ws_report.steps[0].is_error);
    assert!(file_ws_report.final_answer.contains("not a directory"));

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

    let registry = ToolRegistry::with_defaults();
    let ctx = ToolContext::new(temp.path());

    let exact_ok = registry
        .execute("read_file", &ToolInput::from_json_value(&json!({"path": "exact.txt"})), &ctx)
        .expect("file at exact limit should succeed");
    assert_eq!(exact_ok.content.len(), MAX_READ_BYTES as usize);

    assert!(matches!(
        registry.execute("read_file", &ToolInput::from_json_value(&json!({"path": "over.txt"})), &ctx),
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "read_file" && message.contains("read limit")
    ));

    assert!(matches!(
        registry.execute("read_file", &ToolInput::from_json_value(&json!({"path": "binary.bin"})), &ctx),
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "read_file" && message.contains("UTF-8")
    ));

    let config = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        ..AgentConfig::default()
    };
    let agent = Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
        .expect("agent should initialize");
    let ws_report = agent
        .run("/workspace")
        .expect("workspace_info should truncate cleanly");
    assert!(ws_report.final_answer.contains("entries: 58"));
    assert!(
        ws_report
            .final_answer
            .contains("truncated (8 additional entries omitted)")
    );
}

#[cfg(windows)]
#[test]
fn read_write_and_edit_reject_ntfs_junction_escaping_workspace() {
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

    let registry = ToolRegistry::with_defaults();
    let ctx = ToolContext::new(&workspace);

    let read_res = registry.execute(
        "read_file",
        &ToolInput::from_json_value(&json!({"path": "linked_outside/secret.txt"})),
        &ctx,
    );
    let write_res = registry.execute(
        "write_file",
        &ToolInput::from_json_value(&json!({"path": "linked_outside/pwn.txt", "content": "x"})),
        &ctx,
    );
    let edit_res = registry.execute(
        "edit_file",
        &ToolInput::from_json_value(&json!({
            "path": "linked_outside/secret.txt",
            "old_text": "junction-secret",
            "new_text": "hacked"
        })),
        &ctx,
    );
    let _ = fs::remove_dir(&link_dir);

    assert!(matches!(
        read_res,
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "read_file" && message.contains("escapes workspace root")
    ));
    assert!(matches!(
        write_res,
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "write_file" && message.contains("escapes workspace root")
    ));
    assert!(matches!(
        edit_res,
        Err(AgentError::ToolExecution { ref tool, ref message })
            if tool == "edit_file" && message.contains("escapes workspace root")
    ));
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "junction-secret"
    );
    assert!(!outside.join("pwn.txt").exists());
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
    assert!(tools_text.contains("edit_file [workspace-write]"));
    assert!(tools_text.contains("run_command [command]"));

    let mut doctor_out = Vec::new();
    cli::dispatch(cli::Command::Doctor, config.clone(), &mut doctor_out)
        .expect("doctor command should succeed");
    let doctor_text = String::from_utf8(doctor_out).expect("utf8 output");
    assert!(doctor_text.contains("provider:   local-rule"));
    assert!(doctor_text.contains("mode:       ask"));
    assert!(doctor_text.contains("(ok)"));

    let mut version_out = Vec::new();
    cli::dispatch(cli::Command::Version, config.clone(), &mut version_out)
        .expect("version command should succeed");
    let version_text = String::from_utf8(version_out).expect("utf8 output");
    assert!(version_text.contains(concat!("leuild-builder ", env!("CARGO_PKG_VERSION"))));

    let mut run_out = Vec::new();
    let run_cmd = cli::parse_args([
        "leuild-builder-cli",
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

#[test]
fn local_api_server_serves_health_tools_config_run_auth_and_releases_port() {
    let temp = TempDir::new("api-server");
    fs::write(temp.path().join("notes.txt"), "server-read-ok").expect("write notes.txt");

    let mut handle = start_server(ServerConfig {
        bind_addr: "127.0.0.1:0".to_string(),
        auth_token: Some("test-bearer-secret".to_string()),
        agent_config: AgentConfig {
            workspace_root: temp.path().to_path_buf(),
            ..AgentConfig::default()
        },
    })
    .expect("server should start on ephemeral loopback port");

    let base = handle.base_url();
    let addr = handle.addr();
    let client = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .http_status_as_error(false)
            .build(),
    );

    let mut health = client.get(&format!("{base}/health")).call().expect("health");
    assert_eq!(health.status().as_u16(), 200);
    let health_body: Value = health.body_mut().read_json().expect("health json");
    assert_eq!(health_body["status"], "ok");
    assert_eq!(health_body["auth_required"], true);
    assert!(!health_body.to_string().contains("test-bearer-secret"));

    let unauth = client.get(&format!("{base}/tools")).call().expect("unauth tools");
    assert_eq!(unauth.status().as_u16(), 401);

    let mut tools = client
        .get(&format!("{base}/tools"))
        .header("Authorization", "Bearer test-bearer-secret")
        .call()
        .expect("authed tools");
    assert_eq!(tools.status().as_u16(), 200);
    let tools_json: Value = tools.body_mut().read_json().expect("tools json");
    assert_eq!(tools_json["tools"].as_array().map(Vec::len), Some(8));

    let mut cfg = client
        .get(&format!("{base}/v1/config"))
        .header("Authorization", "Bearer test-bearer-secret")
        .call()
        .expect("authed config");
    assert_eq!(cfg.status().as_u16(), 200);
    let cfg_json: Value = cfg.body_mut().read_json().expect("config json");
    assert_eq!(cfg_json["api_key_configured"], false);
    assert_eq!(cfg_json["permission_mode"], "ask");

    let mut run_ok = client
        .post(&format!("{base}/run"))
        .header("Authorization", "Bearer test-bearer-secret")
        .send_json(json!({ "task": "/read notes.txt" }))
        .expect("run request");
    assert_eq!(run_ok.status().as_u16(), 200);
    let run_json: Value = run_ok.body_mut().read_json().expect("run json");
    assert_eq!(run_json["ok"], true);
    assert!(
        run_json["final_answer"]
            .as_str()
            .is_some_and(|s| s.contains("server-read-ok"))
    );

    // Path traversal over HTTP is denied cleanly (tool error recorded, secret never read).
    let mut escape = client
        .post(&format!("{base}/run"))
        .header("Authorization", "Bearer test-bearer-secret")
        .send_json(json!({ "task": "/read ../secret.txt" }))
        .expect("escape request");
    assert_eq!(escape.status().as_u16(), 200);
    let esc_json: Value = escape.body_mut().read_json().expect("escape json");
    assert_eq!(esc_json["steps"][0]["is_error"], true);
    assert!(
        esc_json["final_answer"]
            .as_str()
            .is_some_and(|s| s.contains("escapes workspace root"))
    );

    let wrong_ct = client
        .post(&format!("{base}/run"))
        .header("Authorization", "Bearer test-bearer-secret")
        .header("Content-Type", "text/plain")
        .send(r#"{"task":"/workspace"}"#)
        .expect("wrong content-type request");
    assert_eq!(wrong_ct.status().as_u16(), 415);

    let bad_model = client
        .post(&format!("{base}/run"))
        .header("Authorization", "Bearer test-bearer-secret")
        .send_json(json!({ "task": "hi", "model": "../../v1/files?x=1#" }))
        .expect("bad model request");
    assert_eq!(bad_model.status().as_u16(), 400);

    {
        let mut raw_stream = TcpStream::connect(addr).expect("raw connect");
        let giant = vec![b'A'; 20 * 1024];
        let _ = raw_stream.write_all(&giant);
        let _ = raw_stream.flush();
        let mut resp_buf = String::new();
        let _ = raw_stream.read_to_string(&mut resp_buf);
        assert!(
            resp_buf.contains("431 Request Header Fields Too Large"),
            "expected 431 response, got: {resp_buf}"
        );
    }

    handle.stop();
    assert!(!handle.is_running());
    assert!(TcpStream::connect(addr).is_err());
}

#[test]
fn cli_provider_override_does_not_leak_other_provider_api_key_and_upstream_errors_redact_keys() {
    let bin = env!("CARGO_BIN_EXE_leuild-builder-cli");
    let out = ProcessCommand::new(bin)
        .env("LEUILD_PROVIDER", "openai")
        .env("OPENAI_API_KEY", "sk-openai-only-secret")
        .env_remove("LEUILD_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .args(["run", "--provider", "gemini", "hello"])
        .output()
        .expect("cli should run");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("API key is required for protocol 'gemini'"));
    assert!(!stderr.contains("sk-openai-only-secret"));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind error mock");
    let addr = listener.local_addr().expect("error mock addr");
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(&mut stream);
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        if content_len > 0 {
            let mut body_buf = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body_buf);
        }
        let body = r#"{"error":{"message":"rejected key sk-super-secret-leak-test"}}"#;
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    });

    let cfg = AgentConfig {
        protocol: ApiProtocol::OpenAiCompatible,
        api_base_url: Some(format!("http://{addr}/v1")),
        api_key: Some("sk-super-secret-leak-test".to_string()),
        model: "gpt-4o-mini".to_string(),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        cfg.clone(),
        DynamicProvider::from_config(&cfg).expect("provider"),
        ToolRegistry::with_defaults(),
    )
    .expect("agent");
    let err = agent.run("hi").expect_err("401 should error").to_string();
    assert!(err.contains("HTTP 401"));
    assert!(err.contains("<redacted>"));
    assert!(!err.contains("sk-super-secret-leak-test"));
    srv.join().expect("join error mock");
}

#[test]
fn openai_gemini_and_anthropic_providers_complete_tool_loops_over_http() {
    let temp = TempDir::new("llm-protocols");
    fs::write(temp.path().join("info.txt"), "multi-protocol-verified").expect("write info.txt");

    // 1. OpenAI-compatible mock round trip
    let (oai_base, oai_srv) = spawn_mock_llm_server(2, |turn, target, headers, body| {
        assert_eq!(target, "/v1/chat/completions");
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer test-oai-key")
        );
        if turn == 0 {
            assert_eq!(body["model"], "gpt-4o-mini");
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_oai_1",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"info.txt\"}"
                            }
                        }]
                    }
                }]
            })
        } else {
            assert!(body.to_string().contains("multi-protocol-verified"));
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "OpenAI read: multi-protocol-verified"
                    }
                }]
            })
        }
    });
    let oai_cfg = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        protocol: ApiProtocol::OpenAiCompatible,
        api_base_url: Some(format!("{oai_base}/v1")),
        api_key: Some("test-oai-key".to_string()),
        model: "gpt-4o-mini".to_string(),
        ..AgentConfig::default()
    };
    let oai_agent = Agent::new(
        oai_cfg.clone(),
        DynamicProvider::from_config(&oai_cfg).expect("oai provider"),
        ToolRegistry::with_defaults(),
    )
    .expect("oai agent");
    let oai_report = oai_agent.run("read info.txt").expect("oai run");
    assert_eq!(oai_report.final_answer, "OpenAI read: multi-protocol-verified");
    oai_srv.join().expect("oai server join");

    // 2. Gemini native mock round trip
    let (gem_base, gem_srv) = spawn_mock_llm_server(2, |turn, target, headers, body| {
        assert_eq!(target, "/v1beta/models/gemini-2.5-flash:generateContent");
        assert_eq!(
            headers.get("x-goog-api-key").map(String::as_str),
            Some("test-gem-key")
        );
        if turn == 0 {
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "id": "fc_1",
                                "name": "echo",
                                "args": { "text": "gemini-loop-ok" }
                            }
                        }]
                    }
                }]
            })
        } else {
            assert!(body.to_string().contains("gemini-loop-ok"));
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{ "text": "Gemini done: gemini-loop-ok" }]
                    }
                }]
            })
        }
    });
    let gem_cfg = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        protocol: ApiProtocol::Gemini,
        api_base_url: Some(format!("{gem_base}/v1beta")),
        api_key: Some("test-gem-key".to_string()),
        model: "gemini-2.5-flash".to_string(),
        ..AgentConfig::default()
    };
    let gem_agent = Agent::new(
        gem_cfg.clone(),
        DynamicProvider::from_config(&gem_cfg).expect("gem provider"),
        ToolRegistry::with_defaults(),
    )
    .expect("gem agent");
    let gem_report = gem_agent.run("echo test").expect("gem run");
    assert_eq!(gem_report.final_answer, "Gemini done: gemini-loop-ok");
    gem_srv.join().expect("gem server join");

    // 3. Anthropic native mock round trip
    let (ant_base, ant_srv) = spawn_mock_llm_server(2, |turn, target, headers, body| {
        assert_eq!(target, "/v1/messages");
        assert_eq!(
            headers.get("x-api-key").map(String::as_str),
            Some("test-ant-key")
        );
        assert_eq!(
            headers.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
        if turn == 0 {
            json!({
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "workspace_info",
                    "input": {}
                }]
            })
        } else {
            assert!(body.to_string().contains("info.txt"));
            json!({
                "content": [{
                    "type": "text",
                    "text": "Anthropic saw info.txt"
                }]
            })
        }
    });
    let ant_cfg = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        protocol: ApiProtocol::Anthropic,
        api_base_url: Some(format!("{ant_base}/v1")),
        api_key: Some("test-ant-key".to_string()),
        model: "claude-sonnet-4-5".to_string(),
        ..AgentConfig::default()
    };
    let ant_agent = Agent::new(
        ant_cfg.clone(),
        DynamicProvider::from_config(&ant_cfg).expect("ant provider"),
        ToolRegistry::with_defaults(),
    )
    .expect("ant agent");
    let ant_report = ant_agent.run("inspect workspace").expect("ant run");
    assert_eq!(ant_report.final_answer, "Anthropic saw info.txt");
    ant_srv.join().expect("ant server join");
}

#[test]
fn working_agent_completes_parallel_inspect_approved_edit_and_shell_command() {
    let temp = TempDir::new("working-loop");
    fs::write(temp.path().join("app.txt"), "version = 1\nstatus = draft\n").expect("write app.txt");

    let (base, srv) = spawn_mock_llm_server(4, |turn, _target, _headers, body| match turn {
        0 => json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Inspecting workspace and reading app.txt.",
                    "tool_calls": [
                        {
                            "id": "c1",
                            "type": "function",
                            "function": { "name": "list_dir", "arguments": "{}" }
                        },
                        {
                            "id": "c2",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"path\":\"app.txt\",\"start_line\":1,\"end_line\":5}"
                            }
                        }
                    ]
                }
            }]
        }),
        1 => {
            let text = body.to_string();
            assert!(text.contains("app.txt"));
            assert!(text.contains("2: status = draft"));
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "c3",
                            "type": "function",
                            "function": {
                                "name": "edit_file",
                                "arguments": "{\"path\":\"app.txt\",\"old_text\":\"status = draft\",\"new_text\":\"status = ready\"}"
                            }
                        }]
                    }
                }]
            })
        }
        2 => {
            assert!(body.to_string().contains("+status = ready"));
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "c4",
                            "type": "function",
                            "function": {
                                "name": "run_command",
                                "arguments": "{\"command\":\"echo verify-ok\"}"
                            }
                        }]
                    }
                }]
            })
        }
        _ => {
            assert!(body.to_string().contains("verify-ok"));
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Updated app.txt to ready and verified command output."
                    }
                }]
            })
        }
    });

    let cfg = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        protocol: ApiProtocol::OpenAiCompatible,
        api_base_url: Some(format!("{base}/v1")),
        api_key: Some("k-test".to_string()),
        model: "gpt-4o-mini".to_string(),
        permission_mode: PermissionMode::Ask,
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        cfg.clone(),
        DynamicProvider::from_config(&cfg).expect("provider"),
        ToolRegistry::with_defaults(),
    )
    .expect("agent");

    let mut history = Vec::new();
    let mut approvals = SessionApprovals::default();
    let mut seen_approvals = Vec::new();
    let mut approver = |req: ApprovalRequest| {
        seen_approvals.push(req.tool_name.clone());
        ApprovalDecision::ApproveOnce
    };
    let mut hooks = RunHooks {
        on_approval: Some(&mut approver),
        ..RunHooks::default()
    };

    let report = agent
        .run_conversation(&mut history, "Update app.txt and verify", &mut approvals, &mut hooks)
        .expect("working agent loop should succeed");

    assert_eq!(seen_approvals, vec!["edit_file", "run_command"]);
    assert!(report.final_answer.contains("Updated app.txt"));
    assert_eq!(
        fs::read_to_string(temp.path().join("app.txt")).unwrap(),
        "version = 1\nstatus = ready\n"
    );
    srv.join().expect("mock server join");
}

#[cfg(feature = "gui")]
#[test]
fn gui_state_pauses_on_approval_shows_diff_and_applies_edit() {
    use leuild_builder::gui::{EntryOutcome, GuiState};
    use std::time::{Duration, Instant};

    let temp = TempDir::new("gui-approve");
    fs::write(temp.path().join("note.txt"), "before\n").expect("write note.txt");

    let (base, srv) = spawn_mock_llm_server(2, |turn, _, _, _| {
        if turn == 0 {
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_edit",
                            "type": "function",
                            "function": {
                                "name": "edit_file",
                                "arguments": "{\"path\":\"note.txt\",\"old_text\":\"before\",\"new_text\":\"after\"}"
                            }
                        }]
                    }
                }]
            })
        } else {
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "Applied edit cleanly."
                    }
                }]
            })
        }
    });

    let cfg = AgentConfig {
        workspace_root: temp.path().to_path_buf(),
        protocol: ApiProtocol::OpenAiCompatible,
        api_base_url: Some(format!("{base}/v1")),
        api_key: Some("k-gui".to_string()),
        model: "gpt-4o-mini".to_string(),
        permission_mode: PermissionMode::Ask,
        ..AgentConfig::default()
    };

    let mut state = GuiState::new(cfg, None);
    state.submit_task("change before to after".to_string(), None);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !state.has_pending_approval() && Instant::now() < deadline {
        state.poll_worker();
        thread::sleep(Duration::from_millis(10));
    }

    let req = state
        .pending_approval_request()
        .expect("GUI should pause and surface approval card");
    assert_eq!(req.tool_name, "edit_file");
    assert!(req.detail.contains("-before"));
    assert!(req.detail.contains("+after"));

    state.respond_approval(ApprovalDecision::ApproveOnce);

    let finish_deadline = Instant::now() + Duration::from_secs(5);
    while state.is_running() && Instant::now() < finish_deadline {
        if state.poll_worker() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert!(!state.is_running());
    assert_eq!(fs::read_to_string(temp.path().join("note.txt")).unwrap(), "after\n");
    assert!(matches!(
        state.entries.last().map(|e| &e.outcome),
        Some(EntryOutcome::Success { answer, .. }) if answer.contains("Applied edit cleanly")
    ));
    srv.join().expect("mock server join");
}

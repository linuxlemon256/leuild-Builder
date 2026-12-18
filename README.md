# leuild-Builder

**English** | [简体中文](./README.zh-CN.md)

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![Interface](https://img.shields.io/badge/Interface-Desktop%20GUI%20%2B%20CLI%20%2B%20HTTP%20API-0f766e.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**A Rust working-agent desktop application, CLI, and local HTTP API supporting OpenAI-compatible, Gemini native, and Anthropic native protocols.**

---

## Overview

`leuild-Builder` ships two native binaries built on the same Rust core:

- **`leuild-builder`** — a native desktop workbench (`eframe` / `egui`, OpenGL `glow` backend with automatic system CJK font support and one-click English / Simplified Chinese UI switching), featuring sidebar controls for remote LLM APIs and a built-in local HTTP API server toggle.
- **`leuild-builder-cli`** — a scriptable terminal CLI supporting `run`, `serve`, `tools`, `doctor`, `version`, and `help`.

```mermaid
flowchart LR
    GUI["Desktop GUI (src/main.rs + src/gui.rs)"] --> Agent["Agent Loop (src/agent.rs)"]
    CLI["Terminal CLI (src/bin/leuild-builder-cli.rs + src/cli.rs)"] --> Agent
    Server["Local HTTP API Server (src/server.rs)"] --> Agent
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> LLM["DynamicProvider (src/llm.rs + src/provider.rs)"]
    LLM --> Local["LocalRule (Offline)"]
    LLM --> OpenAI["OpenAI-Compatible (/v1/chat/completions)"]
    LLM --> Gemini["Gemini Native (:generateContent)"]
    LLM --> Anthropic["Anthropic Native (/v1/messages)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
```

## Quick Start

### Prerequisites

- **Rust toolchain**: `rustc` and `cargo` 1.95+ (Rust 2024 edition)
- **System linker & graphics**: MSVC Build Tools + OpenGL on Windows; Xcode Command Line Tools on macOS; standard C toolchain + X11/Wayland dev libs on Linux

### Launch the Desktop GUI

Double-click `leuild-builder.exe` from a release package (or `target\release\leuild-builder.exe`), or start from source:

```powershell
# Launch desktop window via run.ps1
.\run.ps1 run

# Or pass initial workspace / provider / model / language / trace flags
.\run.ps1 run --workspace . --provider openai --model gpt-4o-mini --lang zh --verbose

# Build optimized release executables (target\release\leuild-builder.exe & leuild-builder-cli.exe)
.\run.ps1 build --release
```

Keyboard & top-bar controls inside the desktop workbench:
- `中文` / `EN` button — switch UI language live between English (default) and Simplified Chinese
- `Dark` / `Light` button — toggle neutral dark / warm-paper light themes
- `Enter` — submit the current task prompt
- `F5` — run the `doctor` workspace/configuration check
- `Ctrl+L` — clear execution history

### Connect Remote LLM APIs (Client)

Switch protocols in the GUI sidebar (**API PROVIDER**) or via CLI/environment variables. API keys stay in memory/environment only and are redacted from debug logs and HTTP responses.

```powershell
# 1. OpenAI-compatible (OpenAI / DeepSeek / Qwen / local Ollama / proxies)
$env:LEUILD_PROVIDER     = 'openai'
$env:LEUILD_API_BASE_URL = 'https://api.openai.com/v1' # or http://127.0.0.1:11434/v1 for local Ollama (no key needed)
$env:LEUILD_API_KEY      = '<your-api-key>'            # or OPENAI_API_KEY
.\run.ps1 cli run --verbose "Inspect the workspace and read Cargo.toml"

# 2. Gemini native (uses x-goog-api-key header, never URL query string)
$env:LEUILD_PROVIDER = 'gemini'
$env:GEMINI_API_KEY  = '<your-gemini-key>'
.\run.ps1 cli run --model gemini-2.5-flash --verbose "Inspect the workspace"

# 3. Anthropic native (uses x-api-key + anthropic-version headers)
$env:LEUILD_PROVIDER   = 'anthropic'
$env:ANTHROPIC_API_KEY = '<your-anthropic-key>'
.\run.ps1 cli run --model claude-sonnet-4-5 --verbose "Inspect the workspace"
```

### Start the Local HTTP API Server

Start the loopback HTTP/1.1 JSON server from the GUI sidebar (**LOCAL API SERVER**) or via CLI:

```powershell
# Listen on 127.0.0.1:8787 (optional Bearer token recommended when sharing with local tools)
$env:LEUILD_SERVER_TOKEN = '<optional-token>'
.\run.ps1 cli serve --port 8787 --workspace .
```

Available HTTP endpoints:

| Route | Auth | Purpose |
|---|---|---|
| `GET /health` | Public | Liveness check, active provider/model, workspace status, tool count |
| `GET /tools` | Optional Bearer | List registered tools and their JSON Schemas |
| `GET /v1/config` | Optional Bearer | Redacted runtime configuration (never exposes `api_key` or `auth_token`) |
| `POST /run` | Optional Bearer | Execute a task: `{"task": "/workspace", "max_steps": 8}` |

```powershell
# Example HTTP calls (PowerShell)
Invoke-RestMethod http://127.0.0.1:8787/health
Invoke-RestMethod http://127.0.0.1:8787/run -Method Post `
  -Headers @{ Authorization = "Bearer <optional-token>" } `
  -ContentType "application/json" `
  -Body '{"task": "/workspace"}'
```

### Run directly with Cargo (Cross-Platform)

```bash
cargo test
cargo run --bin leuild-builder
cargo run --bin leuild-builder-cli -- doctor
cargo run --bin leuild-builder-cli -- serve --port 8787

# Headless CLI + HTTP API build (skips GUI / eframe crates)
cargo build --no-default-features --bin leuild-builder-cli
```

> If Windows script execution policy is restricted, invoke `run.ps1` with:
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> In Windows PowerShell 5.1, quote `'--'` when forwarding a literal `--` separator through `run.ps1` (for example, `.\run.ps1 cli run --verbose '--' -literal-task`), because PowerShell consumes unquoted `--`.

## Module Overview

| Module | Path | Responsibility |
|---|---|---|
| Crate Root | `src/lib.rs` | Public library exports and re-exports |
| Desktop Entry | `src/main.rs` | Native GUI binary (`leuild-builder`), Windows GUI subsystem in release |
| Desktop UI | `src/gui.rs` | Bilingual `GuiState`, background worker, provider & local server panels |
| CLI Entry | `src/bin/leuild-builder-cli.rs` | Console CLI & server binary (`leuild-builder-cli`) |
| CLI Core | `src/cli.rs` | Subcommand parsing (`run`, `serve`, `tools`, `doctor`, `version`, `help`) |
| LLM Client | `src/llm.rs` | OpenAI-compatible, Gemini native, and Anthropic native HTTP providers (`ureq` + `rustls/ring`) |
| HTTP Server | `src/server.rs` | Loopback HTTP/1.1 JSON server (`TcpListener`) with Bearer auth and `Drop` port release |
| Agent Core | `src/agent.rs` | Bounded `think -> act -> observe` execution loop and `StepRecord` / `RunReport` |
| Provider Base | `src/provider.rs` | `Provider` trait, structured tool-call messages, and offline `LocalRuleProvider` |
| Tools | `src/tools.rs` | `Tool` trait, JSON Schema specs, deterministic `ToolRegistry`, and built-in read-only tools |
| Config | `src/config.rs` | `ApiProtocol`, redacted `AgentConfig`, and `LEUILD_*` environment variable parsing |
| Error | `src/error.rs` | Unified `AgentError` enum and crate `Result<T>` alias |

## Repository Layout

```text
leuild-Builder/
├── .gitignore
├── Cargo.lock
├── Cargo.toml
├── LICENSE
├── README.md
├── README.zh-CN.md
├── run.ps1
├── src/
│   ├── agent.rs
│   ├── bin/
│   │   └── leuild-builder-cli.rs
│   ├── cli.rs
│   ├── config.rs
│   ├── error.rs
│   ├── gui.rs
│   ├── lib.rs
│   ├── llm.rs
│   ├── main.rs
│   ├── provider.rs
│   ├── server.rs
│   └── tools.rs
└── tests/
    └── agent_integration.rs
```

## Configuration

<details>
<summary>Supported <code>LEUILD_*</code> environment variables</summary>

| Variable | Default | Description |
|---|---|---|
| `LEUILD_AGENT_NAME` | `leuild-builder` | Display name embedded in the system prompt |
| `LEUILD_WORKSPACE` | Current directory | Workspace root enforced by built-in tools |
| `LEUILD_MAX_STEPS` | `8` | Step budget per task (`1..=128`) |
| `LEUILD_PROVIDER` | `local-rule` | Active protocol (`local-rule` / `openai` / `gemini` / `anthropic`) |
| `LEUILD_API_BASE_URL` | Protocol default | Custom API base URL (`http://` or `https://`) |
| `LEUILD_API_KEY` | Protocol env fallback | API key (falls back to `OPENAI_API_KEY` / `GEMINI_API_KEY` / `ANTHROPIC_API_KEY`) |
| `LEUILD_MODEL` | Protocol default | Model identifier (`local-rule-v1`, `gpt-4o-mini`, `gemini-2.5-flash`, `claude-sonnet-4-5`) |
| `LEUILD_TIMEOUT_SECS` | `60` | HTTP request timeout in seconds (`1..=600`) |
| `LEUILD_MAX_TOKENS` | `2048` | Max output tokens per model call (`1..=65536`) |
| `LEUILD_VERBOSE` | `false` (`true` in GUI) | Print step trace (`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`) |
| `LEUILD_LANG` | `en` | Initial desktop GUI language (`en` / `zh`) |
| `LEUILD_SERVER_BIND` | `127.0.0.1:8787` | Local HTTP API server listen address |
| `LEUILD_SERVER_TOKEN` | Unset | Optional Bearer token required by `/tools`, `/v1/config`, `/run` |

</details>

## Verification & Cleanup

```powershell
# Strict warning check, debug build, and all unit + integration tests
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# Optional: requires rustup components clippy and rustfmt
.\run.ps1 lint
.\run.ps1 fmt
```

To remove local build artifacts without touching source files:

```powershell
cargo clean
```

## License

Licensed under the [Apache License 2.0](./LICENSE).

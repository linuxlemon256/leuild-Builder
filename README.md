# leuild-Builder

**English** | [简体中文](./README.zh-CN.md)

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![Dependencies](https://img.shields.io/badge/Dependencies-0%20external%20crates-brightgreen.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**A zero-dependency Rust working-agent skeleton for task planning, safe workspace inspection, and extensible tool execution.**

---

## Overview

`leuild-Builder` provides a clean, offline-buildable Rust starter architecture for building a working agent (`leuild-builder`). It separates the core loop, provider interface, tool registry, configuration loading, and CLI into focused modules with no third-party crate dependencies required out of the box.

```mermaid
flowchart LR
    CLI["CLI (src/cli.rs)"] --> Agent["Agent Loop (src/agent.rs)"]
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> Provider["Provider Trait (src/provider.rs)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
    Registry --> WorkspaceInfo["workspace_info"]
    Registry --> ReadFile["read_file (workspace-confined)"]
    Registry --> Echo["echo"]
```

## Quick Start

### Prerequisites

- **Rust toolchain**: `rustc` and `cargo` 1.85+ (Rust 2024 edition)
- **System linker**: MSVC Build Tools on Windows, or standard C toolchain on Linux/macOS

### Run via `run.ps1` (Windows PowerShell)

```powershell
# Strict warning check, build, and tests
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# Validate configuration and current workspace
.\run.ps1 run doctor

# List built-in tools
.\run.ps1 run tools

# Execute starter agent tasks with step trace
.\run.ps1 run run --verbose "/workspace"
.\run.ps1 run run --verbose "/read Cargo.toml"
```

> If Windows script execution policy is restricted, invoke with:
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> In Windows PowerShell 5.1, quote `'--'` when forwarding a literal `--` separator through `run.ps1` (for example, `.\run.ps1 run run --verbose '--' -literal-task`), because PowerShell consumes unquoted `--`.

### Run directly with Cargo (Cross-Platform)

```bash
cargo test
cargo run -- doctor
cargo run -- tools
cargo run -- run --verbose "/workspace"
cargo run -- run --workspace . --max-steps 4 --verbose -- /read Cargo.toml
```

## Module Overview

| Module | Path | Responsibility |
|---|---|---|
| Crate Root | `src/lib.rs` | Public library exports and re-exports |
| Binary Entry | `src/main.rs` | Process entrypoint, scoped env loading, and exit-code mapping |
| CLI | `src/cli.rs` | Subcommand parsing (`run`, `tools`, `doctor`, `version`, `help`) and output dispatch |
| Agent Core | `src/agent.rs` | Bounded `think -> act -> observe` execution loop and `StepRecord` / `RunReport` |
| Provider | `src/provider.rs` | `Provider` trait, message types, and offline `LocalRuleProvider` |
| Tools | `src/tools.rs` | `Tool` trait, deterministic `ToolRegistry`, and built-in read-only tools |
| Config | `src/config.rs` | `AgentConfig` loading from `LEUILD_*` environment variables and invariant checks |
| Error | `src/error.rs` | Unified `AgentError` enum and crate `Result<T>` alias |

## Starter Directives (`LocalRuleProvider`)

The built-in `LocalRuleProvider` runs completely offline so you can verify the tool loop before wiring a real LLM backend:

- `/workspace` (aliases: `workspace`, `inspect workspace`) — invokes `workspace_info` to list top-level workspace entries
- `/read <relative-path>` — invokes `read_file` to read UTF-8 text files (relative paths strictly confined inside `workspace_root`, max 64 KiB)
- `/echo <text>` — invokes `echo` for pipeline verification
- Any other prompt — prints a summary with the currently registered tools

## CLI Options (`run`)

- `--workspace <PATH>` — override `workspace_root` for this run
- `--max-steps <N>` — override step budget (`1..=128`) for this run
- `-v`, `--verbose` — print step trace before the final answer
- `--` — treat remaining arguments verbatim as the task prompt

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
│   ├── cli.rs
│   ├── config.rs
│   ├── error.rs
│   ├── lib.rs
│   ├── main.rs
│   ├── provider.rs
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
| `LEUILD_MODEL` | `local-rule-v1` | Model identifier passed to `ProviderRequest` |
| `LEUILD_VERBOSE` | `false` | Print step trace (`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`) |

</details>

## Extending the Agent

1. **Connect an LLM backend**: Implement `leuild_builder::Provider` for your target API client and pass it into `Agent::new(config, your_provider, tools)`.
2. **Add custom tools**: Implement `leuild_builder::Tool` and register it with `registry.register(MyTool)`.
3. **Keep security boundaries**: Follow the lexical pre-check + canonical path containment pattern in `leuild_builder::tools::ReadFileTool` before adding write or shell tools.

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

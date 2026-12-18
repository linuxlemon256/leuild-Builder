# leuild-Builder

**English** | [简体中文](./README.zh-CN.md)

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/Interface-Desktop%20GUI%20%2B%20CLI-0f766e.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**A Rust working-agent desktop application and CLI for task planning, safe workspace inspection, and extensible tool execution.**

---

## Overview

`leuild-Builder` ships two native binaries built on the same Rust core:

- **`leuild-builder`** — a native desktop workbench (`eframe` / `egui`, OpenGL `glow` backend with automatic system CJK font support and one-click English / Simplified Chinese UI switching) that launches directly on double-click with no console window on Windows release builds.
- **`leuild-builder-cli`** — a scriptable terminal CLI for `run`, `tools`, `doctor`, `version`, and `help`.

```mermaid
flowchart LR
    GUI["Desktop GUI (src/main.rs + src/gui.rs)"] --> Agent["Agent Loop (src/agent.rs)"]
    CLI["Terminal CLI (src/bin/leuild-builder-cli.rs + src/cli.rs)"] --> Agent
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> Provider["Provider Trait (src/provider.rs)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
    Registry --> WorkspaceInfo["workspace_info"]
    Registry --> ReadFile["read_file (workspace-confined)"]
    Registry --> Echo["echo"]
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

# Or pass initial workspace / step-budget / language / trace flags
.\run.ps1 run --workspace . --max-steps 12 --lang zh --verbose

# Build optimized release executables (target\release\leuild-builder.exe & leuild-builder-cli.exe)
.\run.ps1 build --release
```

Keyboard & top-bar controls inside the desktop workbench:
- `中文` / `EN` button — switch UI language live between English (default) and Simplified Chinese
- `Dark` / `Light` button — toggle neutral dark / warm-paper light themes
- `Enter` — submit the current task prompt
- `F5` — run the `doctor` workspace/configuration check
- `Ctrl+L` — clear execution history

### Run the Terminal CLI via `run.ps1` (Windows PowerShell)

```powershell
# Strict warning check, build, and tests
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# Validate configuration and current workspace
.\run.ps1 cli doctor

# List built-in tools
.\run.ps1 cli tools

# Execute starter agent tasks with step trace
.\run.ps1 cli run --verbose "/workspace"
.\run.ps1 cli run --verbose "/read Cargo.toml"
```

> If Windows script execution policy is restricted, invoke with:
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> In Windows PowerShell 5.1, quote `'--'` when forwarding a literal `--` separator through `run.ps1` (for example, `.\run.ps1 cli run --verbose '--' -literal-task`), because PowerShell consumes unquoted `--`.

### Run directly with Cargo (Cross-Platform)

```bash
cargo test
cargo run --bin leuild-builder
cargo run --bin leuild-builder-cli -- doctor
cargo run --bin leuild-builder-cli -- run --workspace . --max-steps 4 --verbose -- /read Cargo.toml

# Headless zero-dependency CLI-only build (skips GUI / eframe crates)
cargo build --no-default-features --bin leuild-builder-cli
```

## Module Overview

| Module | Path | Responsibility |
|---|---|---|
| Crate Root | `src/lib.rs` | Public library exports and re-exports |
| Desktop Entry | `src/main.rs` | Native GUI binary (`leuild-builder`), Windows GUI subsystem in release |
| Desktop UI | `src/gui.rs` | `GuiState` controller, background worker thread, and `eframe`/`egui` workbench |
| CLI Entry | `src/bin/leuild-builder-cli.rs` | Console CLI binary (`leuild-builder-cli`) |
| CLI Core | `src/cli.rs` | Subcommand parsing (`run`, `tools`, `doctor`, `version`, `help`) and output dispatch |
| Agent Core | `src/agent.rs` | Bounded `think -> act -> observe` execution loop and `StepRecord` / `RunReport` |
| Provider | `src/provider.rs` | `Provider` trait, message types, and offline `LocalRuleProvider` |
| Tools | `src/tools.rs` | `Tool` trait, deterministic `ToolRegistry`, and built-in read-only tools |
| Config | `src/config.rs` | `AgentConfig` loading from `LEUILD_*` environment variables and invariant checks |
| Error | `src/error.rs` | Unified `AgentError` enum and crate `Result<T>` alias |

## Starter Directives (`LocalRuleProvider`)

The built-in `LocalRuleProvider` runs completely offline in both the Desktop GUI and CLI so you can verify the tool loop before wiring a real LLM backend:

- `/workspace` (aliases: `workspace`, `inspect workspace`) — invokes `workspace_info` to list top-level workspace entries
- `/read <relative-path>` — invokes `read_file` to read UTF-8 text files (relative paths strictly confined inside `workspace_root`, max 64 KiB)
- `/echo <text>` — invokes `echo` for pipeline verification
- Any other prompt — prints a summary with the currently registered tools

## CLI Options (`leuild-builder-cli run`)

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
│   ├── bin/
│   │   └── leuild-builder-cli.rs
│   ├── cli.rs
│   ├── config.rs
│   ├── error.rs
│   ├── gui.rs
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
| `LEUILD_VERBOSE` | `false` (`true` default in GUI) | Print step trace (`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`) |
| `LEUILD_LANG` | `en` | Initial desktop GUI language (`en` / `zh`) |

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

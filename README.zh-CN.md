# leuild-Builder

[English](./README.md) | **简体中文**

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![Dependencies](https://img.shields.io/badge/Dependencies-0%20external%20crates-brightgreen.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**零外部依赖的 Rust 工作型 Agent 骨架，用于任务规划、安全工作区巡检与可扩展工具执行。**

---

## 概览

`leuild-Builder` 为工作型 Agent（`leuild-builder`）提供了一套结构清晰、可离线编译的 Rust 起始架构。项目将执行循环、决策提供方接口、工具注册表、配置加载与命令行交互拆分为独立模块，开箱无需任何第三方 crate 依赖。

```mermaid
flowchart LR
    CLI["CLI (src/cli.rs)"] --> Agent["Agent 执行循环 (src/agent.rs)"]
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> Provider["Provider Trait (src/provider.rs)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
    Registry --> WorkspaceInfo["workspace_info"]
    Registry --> ReadFile["read_file (工作区路径隔离)"]
    Registry --> Echo["echo"]
```

## 快速开始

### 环境要求

- **Rust 工具链**：`rustc` 与 `cargo` 1.85+（Rust 2024 Edition）
- **系统链接器**：Windows 需 MSVC Build Tools，Linux/macOS 需标准 C 工具链

### 通过 `run.ps1` 运行（Windows PowerShell）

```powershell
# 严格告警检查、构建与全量测试
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# 校验运行配置与当前工作区目录
.\run.ps1 run doctor

# 查看内置工具列表
.\run.ps1 run tools

# 运行示例任务并输出步骤轨迹
.\run.ps1 run run --verbose "/workspace"
.\run.ps1 run run --verbose "/read Cargo.toml"
```

> 若 Windows 脚本执行策略受限，可使用以下命令调用：
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> 在 Windows PowerShell 5.1 中，如需通过 `run.ps1` 向程序原样传递 `--` 分隔符，请使用单引号包裹 `'--'`（例如 `.\run.ps1 run run --verbose '--' -literal-task`），避免 PowerShell 提前吞掉未加引号的 `--`。

### 直接使用 Cargo 运行（跨平台）

```bash
cargo test
cargo run -- doctor
cargo run -- tools
cargo run -- run --verbose "/workspace"
cargo run -- run --workspace . --max-steps 4 --verbose -- /read Cargo.toml
```

## 模块总览

| 模块 | 路径 | 职责 |
|---|---|---|
| 库入口 | `src/lib.rs` | 公开库模块与核心类型重导出 |
| 程序入口 | `src/main.rs` | 进程入口、按需环境变量加载与退出码映射 |
| 命令行 | `src/cli.rs` | 子命令解析（`run`、`tools`、`doctor`、`version`、`help`）与输出分发 |
| Agent 核心 | `src/agent.rs` | 有界 `思考 -> 执行 -> 观察` 循环及 `StepRecord` / `RunReport` 记录 |
| 决策提供方 | `src/provider.rs` | `Provider` trait、消息结构及离线 `LocalRuleProvider` |
| 工具系统 | `src/tools.rs` | `Tool` trait、有序 `ToolRegistry` 及内置只读安全工具 |
| 配置管理 | `src/config.rs` | 从 `LEUILD_*` 环境变量加载 `AgentConfig` 并校验约束 |
| 错误定义 | `src/error.rs` | 统一 `AgentError` 枚举与全局 `Result<T>` 别名 |

## 内置示例指令（`LocalRuleProvider`）

内置的 `LocalRuleProvider` 可完全离线运行，方便在接入真实大模型 API 前验证完整的工具调用闭环：

- `/workspace`（别名：`workspace`、`inspect workspace`）：调用 `workspace_info` 列出工作区顶层条目
- `/read <相对路径>`：调用 `read_file` 读取工作区内的 UTF-8 文本文件（严格限制在 `workspace_root` 内，上限 64 KiB）
- `/echo <文本>`：调用 `echo` 验证工具路由与返回链路
- 其他任意文本：输出任务摘要及当前已注册工具列表

## CLI 参数（`run`）

- `--workspace <PATH>`：为本次运行覆盖 `workspace_root`
- `--max-steps <N>`：为本次运行覆盖最大执行步数（`1..=128`）
- `-v`、`--verbose`：在最终结果前打印每一步执行轨迹
- `--`：将其后所有参数原样作为任务提示词处理

## 仓库结构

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

## 环境变量配置

<details>
<summary>查看支持的 <code>LEUILD_*</code> 环境变量</summary>

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `LEUILD_AGENT_NAME` | `leuild-builder` | 写入系统提示词的 Agent 名称 |
| `LEUILD_WORKSPACE` | 当前工作目录 | 内置工具强制隔离的工作区根目录 |
| `LEUILD_MAX_STEPS` | `8` | 单次任务最大步数预算（`1..=128`） |
| `LEUILD_MODEL` | `local-rule-v1` | 透传给 `ProviderRequest` 的模型标识 |
| `LEUILD_VERBOSE` | `false` | 是否打印步骤轨迹（`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`） |

</details>

## 二次开发与扩展

1. **接入真实 LLM 后端**：为目标模型客户端实现 `leuild_builder::Provider` trait，并在构造 `Agent::new(config, your_provider, tools)` 时传入。
2. **注册自定义工具**：实现 `leuild_builder::Tool` trait，并通过 `registry.register(MyTool)` 挂载到注册表。
3. **保持安全边界**：在新增文件写入或命令执行类工具前，请沿用 `leuild_builder::tools::ReadFileTool` 的词法预检 + 规范路径边界约束模式。

## 验证与清理

```powershell
# 严格告警检查、调试构建与单元/集成测试
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# 可选：需本机工具链已安装 clippy 与 rustfmt 组件
.\run.ps1 lint
.\run.ps1 fmt
```

清理本地编译产物（不影响源码）：

```powershell
cargo clean
```

## 许可证

本项目基于 [Apache License 2.0](./LICENSE) 开源。

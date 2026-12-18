# leuild-Builder

[English](./README.md) | **简体中文**

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/Interface-Desktop%20GUI%20%2B%20CLI-0f766e.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**基于 Rust 编写的工作型 Agent 桌面客户端与命令行工具，用于任务规划、安全工作区巡检与可扩展工具执行。**

---

## 概览

`leuild-Builder` 基于同一套 Rust 核心库同时提供两个原生可执行程序：

- **`leuild-builder`**：原生桌面图形工作台（基于 `eframe` / `egui` 与 OpenGL `glow` 后端，内置系统字体中文回退并支持中英双界面一键切换），Windows Release 版双击直接打开窗体，无背景黑框。
- **`leuild-builder-cli`**：适合脚本与终端调用的命令行工具，支持 `run`、`tools`、`doctor`、`version` 与 `help`。

```mermaid
flowchart LR
    GUI["桌面 GUI (src/main.rs + src/gui.rs)"] --> Agent["Agent 执行循环 (src/agent.rs)"]
    CLI["终端 CLI (src/bin/leuild-builder-cli.rs + src/cli.rs)"] --> Agent
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> Provider["Provider Trait (src/provider.rs)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
    Registry --> WorkspaceInfo["workspace_info"]
    Registry --> ReadFile["read_file (工作区路径隔离)"]
    Registry --> Echo["echo"]
```

## 快速开始

### 环境要求

- **Rust 工具链**：`rustc` 与 `cargo` 1.95+（Rust 2024 Edition）
- **系统链接器与图形环境**：Windows 需 MSVC Build Tools 与 OpenGL；macOS 需 Xcode Command Line Tools；Linux 需标准 C 工具链与 X11/Wayland 开发库

### 启动桌面图形窗口

解压 Release 软件包后直接双击 `leuild-builder.exe`（或运行 `target\release\leuild-builder.exe`），也可从源码启动：

```powershell
# 通过 run.ps1 启动桌面窗口
.\run.ps1 run

# 指定初始工作区、步数上限、界面语言或步骤轨迹开关启动
.\run.ps1 run --workspace . --max-steps 12 --lang zh --verbose

# 编译 Release 优化版双可执行文件（target\release\leuild-builder.exe 与 leuild-builder-cli.exe）
.\run.ps1 build --release
```

桌面工作台快捷操作：
- 顶栏 `中文` / `EN` 按钮：实时切换简体中文与英文界面（默认英文）
- 顶栏 `Dark` / `Light`（`深色` / `浅色`）按钮：切换暖纸白与深石墨主题
- `Enter`：提交当前任务提示词
- `F5`：执行 `doctor` 工作区与配置体检
- `Ctrl+L`：清空当前执行记录

### 通过 `run.ps1` 运行终端 CLI（Windows PowerShell）

```powershell
# 严格告警检查、构建与全量测试
.\run.ps1 check
.\run.ps1 build
.\run.ps1 test

# 校验运行配置与当前工作区目录
.\run.ps1 cli doctor

# 查看内置工具列表
.\run.ps1 cli tools

# 运行示例任务并输出步骤轨迹
.\run.ps1 cli run --verbose "/workspace"
.\run.ps1 cli run --verbose "/read Cargo.toml"
```

> 若 Windows 脚本执行策略受限，可使用以下命令调用：
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> 在 Windows PowerShell 5.1 中，如需通过 `run.ps1` 向程序原样传递 `--` 分隔符，请使用单引号包裹 `'--'`（例如 `.\run.ps1 cli run --verbose '--' -literal-task`），避免 PowerShell 提前吞掉未加引号的 `--`。

### 直接使用 Cargo 运行（跨平台）

```bash
cargo test
cargo run --bin leuild-builder
cargo run --bin leuild-builder-cli -- doctor
cargo run --bin leuild-builder-cli -- run --workspace . --max-steps 4 --verbose -- /read Cargo.toml

# 无头零依赖纯终端 CLI 构建（跳过 GUI / eframe 依赖）
cargo build --no-default-features --bin leuild-builder-cli
```

## 模块总览

| 模块 | 路径 | 职责 |
|---|---|---|
| 库入口 | `src/lib.rs` | 公开库模块与核心类型重导出 |
| 桌面入口 | `src/main.rs` | 原生桌面软件入口（`leuild-builder`，Release 版启用 Windows GUI 子系统） |
| 桌面界面 | `src/gui.rs` | `GuiState` 状态控制、后台执行线程与 `eframe`/`egui` 图形工作台 |
| CLI 入口 | `src/bin/leuild-builder-cli.rs` | 终端命令行程序入口（`leuild-builder-cli`） |
| CLI 核心 | `src/cli.rs` | 子命令解析（`run`、`tools`、`doctor`、`version`、`help`）与输出分发 |
| Agent 核心 | `src/agent.rs` | 有界 `思考 -> 执行 -> 观察` 循环及 `StepRecord` / `RunReport` 记录 |
| 决策提供方 | `src/provider.rs` | `Provider` trait、消息结构及离线 `LocalRuleProvider` |
| 工具系统 | `src/tools.rs` | `Tool` trait、有序 `ToolRegistry` 及内置只读安全工具 |
| 配置管理 | `src/config.rs` | 从 `LEUILD_*` 环境变量加载 `AgentConfig` 并校验约束 |
| 错误定义 | `src/error.rs` | 统一 `AgentError` 枚举与全局 `Result<T>` 别名 |

## 内置示例指令（`LocalRuleProvider`）

内置的 `LocalRuleProvider` 在桌面 GUI 与 CLI 中均可完全离线运行，方便在接入真实大模型 API 前验证完整的工具调用闭环：

- `/workspace`（别名：`workspace`、`inspect workspace`）：调用 `workspace_info` 列出工作区顶层条目
- `/read <相对路径>`：调用 `read_file` 读取工作区内的 UTF-8 文本文件（严格限制在 `workspace_root` 内，上限 64 KiB）
- `/echo <文本>`：调用 `echo` 验证工具路由与返回链路
- 其他任意文本：输出任务摘要及当前已注册工具列表

## CLI 参数（`leuild-builder-cli run`）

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

## 环境变量配置

<details>
<summary>查看支持的 <code>LEUILD_*</code> 环境变量</summary>

| 变量名 | 默认值 | 说明 |
|---|---|---|
| `LEUILD_AGENT_NAME` | `leuild-builder` | 写入系统提示词的 Agent 名称 |
| `LEUILD_WORKSPACE` | 当前工作目录 | 内置工具强制隔离的工作区根目录 |
| `LEUILD_MAX_STEPS` | `8` | 单次任务最大步数预算（`1..=128`） |
| `LEUILD_MODEL` | `local-rule-v1` | 透传给 `ProviderRequest` 的模型标识 |
| `LEUILD_VERBOSE` | `false`（GUI 默认 `true`） | 是否打印步骤轨迹（`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`） |
| `LEUILD_LANG` | `en` | 桌面界面初始语言（`en` / `zh`） |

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

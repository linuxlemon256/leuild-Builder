# leuild-Builder

[English](./README.md) | **简体中文**

[![Rust Edition](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)
[![Interface](https://img.shields.io/badge/Interface-Desktop%20GUI%20%2B%20CLI%20%2B%20HTTP%20API-0f766e.svg)](./Cargo.toml)
[![License](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](./LICENSE)

**基于 Rust 编写的工作型 Agent 桌面客户端、终端 CLI 与本地 HTTP API 服务，原生支持 OpenAI 兼容、Gemini 与 Anthropic 三种大模型协议。**

---

## 概览

`leuild-Builder` 基于同一套 Rust 核心库同时提供两个原生可执行程序：

- **`leuild-builder`**：原生桌面工作型 Agent 工作台（基于 `eframe` / `egui` 与 OpenGL `glow` 后端，内置系统字体中文回退与中英一键切换），支持多轮持久化会话、完整代码工作工具箱（`list_dir` / `search_files` / 行号 `read_file` / `write_file` / `edit_file` / `run_command`）、带 Diff 预览的实时审批卡、可随时停止的执行流、可选本机系统加密记住 API 密钥，以及本地 HTTP API 服务启停。
- **`leuild-builder-cli`**：适合脚本与终端调用的命令行工具，支持 `run`、`serve`、`tools`、`doctor`、`version` 与 `help`。

```mermaid
flowchart LR
    GUI["桌面 GUI (src/main.rs + src/gui.rs)"] --> Agent["Agent 执行循环 (src/agent.rs)"]
    CLI["终端 CLI (src/bin/leuild-builder-cli.rs + src/cli.rs)"] --> Agent
    Server["本地 HTTP API 服务 (src/server.rs)"] --> Agent
    Config["AgentConfig (src/config.rs)"] --> Agent
    Agent --> LLM["DynamicProvider (src/llm.rs + src/provider.rs)"]
    LLM --> Local["本地规则（离线）"]
    LLM --> OpenAI["OpenAI 兼容 (/v1/chat/completions)"]
    LLM --> Gemini["Gemini 原生 (:generateContent)"]
    LLM --> Anthropic["Anthropic 原生 (/v1/messages)"]
    Agent --> Registry["ToolRegistry (src/tools.rs)"]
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

# 指定初始工作区、模型协议、模型名、界面语言或步骤轨迹开关启动
.\run.ps1 run --workspace . --provider openai --model gpt-4o-mini --lang zh --verbose

# 编译 Release 优化版双可执行文件（target\release\leuild-builder.exe 与 leuild-builder-cli.exe）
.\run.ps1 build --release
```

桌面工作台快捷操作：
- 左侧 `会话` / `配置` 双页签：快速切换历史多轮对话，或调整模型接口、权限模式与本地服务
- 顶栏 `中文` / `EN` 按钮：实时切换简体中文与英文界面（默认英文）
- 顶栏 `Dark` / `Light`（`深色` / `浅色`）按钮：切换暖纸白与深石墨主题
- `Enter` / `Shift+Enter`：发送消息 / 多行输入换行（运行中点击 `停止` 可立即中断）
- `Ctrl+N`：新建多轮会话
- `F5`：执行 `doctor` 工作区与配置体检
- `Ctrl+L`：清空当前会话记录

### 内置工作工具箱与权限模式

`leuild-Builder` 内置 8 个工作工具，支持单轮多工具并行调用与工具报错自愈反馈：

- **只读检查（`[只读]`）**：`list_dir`（递归目录树）、`search_files`（全库代码检索）、`read_file`（支持 `start_line`/`end_line` 行号分片精读）、`workspace_info`、`echo`
- **工作区写入（`[写入]`）**：`write_file`（创建/覆盖文件并生成 Diff 预览）、`edit_file`（精确替换与统一 Diff，自动适配 CRLF；拦截越界路径、符号链接/Junction 逃逸与 `.git` 目录写入）
- **命令执行（`[命令]`）**：`run_command`（Windows 调用无黑框 PowerShell，Unix 调用 `sh`，支持超时强杀子进程树与有界输出；以当前系统用户权限运行并在审批卡片中显式提示）

提供三种权限模式（支持 GUI 选择、`--mode` 参数与 `LEUILD_PERMISSION_MODE` 环境变量）：
- **`ask`**（默认）：只读/搜索工具自动执行；写文件与执行命令前暂停并弹出审批卡（支持 **本次同意 / 本会话放行 / 拒绝并附带反馈**）
- **`workspace-write`**：工作区内写改文件自动放行，执行 Shell 命令前仍需确认
- **`read-only`**：严格禁止写入与命令执行（未设置 Bearer 令牌的本地 HTTP `POST /run` 会自动强制降级为只读模式）

### 本地持久化与系统加密密钥存储

桌面端偏好配置（`settings.json`）与多轮会话记录（`sessions/*.json`）自动保存在操作系统用户目录（Windows 位于 `%APPDATA%\leuild-builder`，Linux 位于 `~/.config/leuild-builder`，macOS 位于 `~/Library/Application Support/leuild-builder`），绝不写入项目代码仓库。
勾选 **记住密钥（本机用户级加密保存）** 后，API 密钥按 `(协议, 端点 Origin)` 独立隔离存储：Windows 使用系统原生 **DPAPI (`CurrentUser`)** 加密落盘，Unix 使用 `0600` 仅属主可读权限保存，且继续兼容环境变量。

### 接入远程大模型 API（客户端）

可在桌面端左侧 **模型接口** 直接切换并填写，也可通过 CLI 或环境变量配置。API 密钥仅存内存/环境变量，绝不落盘，并在日志与 HTTP 响应中严格脱敏。

```powershell
# 1. OpenAI 兼容协议（支持 OpenAI / DeepSeek / 通义千问 / 本地 Ollama / 各类中转站）
$env:LEUILD_PROVIDER     = 'openai'
$env:LEUILD_API_BASE_URL = 'https://api.openai.com/v1' # 连本机 Ollama 可填 http://127.0.0.1:11434/v1（免密钥）
$env:LEUILD_API_KEY      = '<你的-api-key>'            # 也可直接用 OPENAI_API_KEY
.\run.ps1 cli run --verbose "Inspect the workspace and read Cargo.toml"

# 2. Gemini 原生协议（通过 x-goog-api-key 请求头鉴权，密钥不进 URL）
$env:LEUILD_PROVIDER = 'gemini'
$env:GEMINI_API_KEY  = '<你的-gemini-key>'
.\run.ps1 cli run --model gemini-2.5-flash --verbose "Inspect the workspace"

# 3. Anthropic 原生协议（通过 x-api-key 与 anthropic-version 请求头鉴权）
$env:LEUILD_PROVIDER   = 'anthropic'
$env:ANTHROPIC_API_KEY = '<你的-anthropic-key>'
.\run.ps1 cli run --model claude-sonnet-4-5 --verbose "Inspect the workspace"
```

### 启动本地 HTTP API 服务端

可在桌面端左侧 **本地服务接口** 一键启停，或通过 CLI 启动：

```powershell
# 默认仅监听本机回环 127.0.0.1:8787（可选配置 Bearer 鉴权令牌）
$env:LEUILD_SERVER_TOKEN = '<可选鉴权令牌>'
.\run.ps1 cli serve --port 8787 --workspace .
```

提供的 HTTP 路由：

| 路由 | 鉴权 | 用途 |
|---|---|---|
| `GET /health` | 公开 | 存活探测、当前协议/模型、工作区健康状态与工具数量 |
| `GET /tools` | 可选 Bearer | 列出已注册工具及 JSON Schema |
| `GET /v1/config` | 可选 Bearer | 返回脱敏后的当前运行配置（绝不返回 `api_key` 与 `auth_token`） |
| `POST /run` | 可选 Bearer | 提交任务执行：`{"task": "/workspace", "max_steps": 8}` |

```powershell
# PowerShell 调用示例
Invoke-RestMethod http://127.0.0.1:8787/health
Invoke-RestMethod http://127.0.0.1:8787/run -Method Post `
  -Headers @{ Authorization = "Bearer <可选鉴权令牌>" } `
  -ContentType "application/json" `
  -Body '{"task": "/workspace"}'
```

### 直接使用 Cargo 运行（跨平台）

```bash
cargo test
cargo run --bin leuild-builder
cargo run --bin leuild-builder-cli -- doctor
cargo run --bin leuild-builder-cli -- serve --port 8787

# 无头 CLI + HTTP API 构建（跳过 GUI / eframe 依赖）
cargo build --no-default-features --bin leuild-builder-cli
```

> 若 Windows 脚本执行策略受限，可使用以下命令调用 `run.ps1`：
> `powershell -NoProfile -ExecutionPolicy Bypass -File .\run.ps1 test`
>
> 在 Windows PowerShell 5.1 中，如需通过 `run.ps1` 原样传递 `--` 分隔符，请用单引号包裹 `'--'`（例如 `.\run.ps1 cli run --verbose '--' -literal-task`）。

## 模块总览

| 模块 | 路径 | 职责 |
|---|---|---|
| 库入口 | `src/lib.rs` | 公开库模块与核心类型重导出 |
| 桌面入口 | `src/main.rs` | 原生桌面软件入口（`leuild-builder`，Release 版启用 Windows GUI 子系统） |
| 桌面界面 | `src/gui.rs` | 中英双语 `GuiState`、后台执行线程、多协议配置与本地服务控制面板 |
| CLI 入口 | `src/bin/leuild-builder-cli.rs` | 终端 CLI 与 API 服务入口（`leuild-builder-cli`） |
| CLI 核心 | `src/cli.rs` | 子命令解析（`run`、`serve`、`tools`、`doctor`、`version`、`help`） |
| 模型客户端 | `src/llm.rs` | OpenAI 兼容 / Gemini 原生 / Anthropic 原生 HTTP 客户端（`ureq` + `rustls/ring`） |
| 本地服务端 | `src/server.rs` | 回环 HTTP/1.1 JSON 服务端（`TcpListener`），支持 Bearer 鉴权与 `Drop` 自动释放端口 |
| Agent 核心 | `src/agent.rs` | 有界 `思考 -> 执行 -> 观察` 循环及 `StepRecord` / `RunReport` 记录 |
| 提供方基类 | `src/provider.rs` | `Provider` trait、结构化工具调用消息与离线 `LocalRuleProvider` |
| 持久化存储 | `src/storage.rs` | 原子写盘的设置/多轮会话存档与按 `(协议, Origin)` 隔离的系统加密密钥存储 |
| 工具系统 | `src/tools.rs` | `Tool` trait、`ToolSafety`、`ToolRegistry`、统一 Diff 与完整读写/搜索/目录树/可中断命令工具箱 |
| 配置管理 | `src/config.rs` | `ApiProtocol`、脱敏 `AgentConfig` 与 `LEUILD_*` 环境变量解析 |
| 错误定义 | `src/error.rs` | 统一 `AgentError` 枚举与全局 `Result<T>` 别名 |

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
│   ├── llm.rs
│   ├── main.rs
│   ├── provider.rs
│   ├── server.rs
│   ├── storage.rs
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
| `LEUILD_MAX_STEPS` | `24` | 单次任务最大步数预算（`1..=128`） |
| `LEUILD_PERMISSION_MODE` | `ask` | 工具权限模式（`ask` / `workspace-write` / `read-only`） |
| `LEUILD_PROVIDER` | `local-rule` | 当前模型协议（`local-rule` / `openai` / `gemini` / `anthropic`） |
| `LEUILD_API_BASE_URL` | 协议默认地址 | 自定义接口基址（`http://` 或 `https://`） |
| `LEUILD_API_KEY` | 按协议回退 | 模型 API 密钥（自动回退 `OPENAI_API_KEY` / `GEMINI_API_KEY` / `ANTHROPIC_API_KEY`） |
| `LEUILD_MODEL` | 协议默认模型 | 模型标识（`local-rule-v1`、`gpt-4o-mini`、`gemini-2.5-flash`、`claude-sonnet-4-5`） |
| `LEUILD_TIMEOUT_SECS` | `60` | 远程 API 请求超时秒数（`1..=600`） |
| `LEUILD_MAX_TOKENS` | `2048` | 单次模型最大输出 token 数（`1..=65536`） |
| `LEUILD_VERBOSE` | `false`（GUI 默认 `true`） | 是否打印步骤轨迹（`true`/`false`/`1`/`0`/`yes`/`no`/`on`/`off`） |
| `LEUILD_LANG` | `en` | 桌面界面初始语言（`en` / `zh`） |
| `LEUILD_SERVER_BIND` | `127.0.0.1:8787` | 本地 HTTP API 服务绑定地址 |
| `LEUILD_SERVER_TOKEN` | 未设置 | 可选 Bearer 鉴权令牌（保护 `/tools`、`/v1/config`、`/run`） |

</details>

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

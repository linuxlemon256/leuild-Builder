use std::env;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

use crate::agent::{Agent, StepRecord};
use crate::cli::{self, Command};
use crate::config::{
    AgentConfig, ApiProtocol, DEFAULT_SERVER_BIND, MAX_ALLOWED_STEPS, MAX_ALLOWED_TOKENS,
    MAX_TIMEOUT_SECS,
};
use crate::error::AgentError;
use crate::llm::DynamicProvider;
use crate::server::{ServerConfig, ServerHandle, start_server};
use crate::tools::{ToolRegistry, ToolSpec};

/// Display language for the desktop workbench UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UiLanguage {
    #[default]
    En,
    Zh,
}

impl UiLanguage {
    /// Parses a language code from CLI flags or `LEUILD_LANG`.
    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        let base = normalized.split('.').next().unwrap_or("");
        match base {
            "en" | "en-us" | "en_us" | "en-gb" | "en_gb" | "english" => Some(Self::En),
            "zh" | "zh-cn" | "zh_cn" | "zh-hans" | "zh_hans" | "cn" | "chinese" | "中文" => {
                Some(Self::Zh)
            }
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::En => Self::Zh,
            Self::Zh => Self::En,
        }
    }

    pub fn switch_button_label(self) -> &'static str {
        match self {
            Self::En => "中文",
            Self::Zh => "EN",
        }
    }

    fn text(self, en: &'static str, zh: &'static str) -> &'static str {
        match self {
            Self::En => en,
            Self::Zh => zh,
        }
    }
}

fn protocol_label(protocol: ApiProtocol, lang: UiLanguage) -> &'static str {
    match protocol {
        ApiProtocol::LocalRule => lang.text("Local (Offline)", "本地规则（离线）"),
        ApiProtocol::OpenAiCompatible => lang.text("OpenAI Compatible", "OpenAI 兼容"),
        ApiProtocol::Gemini => lang.text("Gemini Native", "Gemini 原生"),
        ApiProtocol::Anthropic => lang.text("Anthropic Native", "Anthropic 原生"),
    }
}

/// Workspace directory health summary rendered in the left rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceStatus {
    Ready,
    Missing,
    NotDirectory,
    Empty,
}

impl WorkspaceStatus {
    pub fn check(raw_path: &str) -> Self {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return Self::Empty;
        }
        let path = Path::new(trimmed);
        if path.is_dir() {
            Self::Ready
        } else if path.exists() {
            Self::NotDirectory
        } else {
            Self::Missing
        }
    }

    pub fn label(self, lang: UiLanguage) -> &'static str {
        match self {
            Self::Ready => lang.text("Ready (directory)", "就绪（目录有效）"),
            Self::Missing => lang.text("Missing path", "路径不存在"),
            Self::NotDirectory => lang.text("Not a directory", "不是目录"),
            Self::Empty => lang.text("Path is empty", "路径为空"),
        }
    }
}

/// Outcome recorded for a single entry in the desktop execution stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryOutcome {
    Success {
        answer: String,
        steps: Vec<StepRecord>,
    },
    Error(String),
}

/// Single rendered turn in the workbench transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub id: usize,
    pub prompt: String,
    pub outcome: EntryOutcome,
}

struct InFlightRun {
    prompt: String,
    rx: Receiver<EntryOutcome>,
}

/// Pure application state separated from `eframe` rendering for unit testing.
pub struct GuiState {
    pub workspace_input: String,
    pub agent_name_input: String,
    pub protocol: ApiProtocol,
    pub api_base_url_input: String,
    pub api_key_input: String,
    pub show_api_key: bool,
    pub model_name: String,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    pub max_steps: usize,
    pub verbose: bool,
    pub dark_mode: bool,
    pub language: UiLanguage,
    pub server_bind_input: String,
    pub server_token_input: String,
    pub show_server_token: bool,
    pub task_input: String,
    pub banner_notice: Option<String>,
    pub entries: Vec<TranscriptEntry>,
    pub tool_specs: Vec<ToolSpec>,
    next_entry_id: usize,
    in_flight: Option<InFlightRun>,
    server_handle: Option<ServerHandle>,
    needs_input_focus: bool,
    cached_ws_path: String,
    cached_ws_status: WorkspaceStatus,
    last_copied_entry_id: Option<usize>,
}

impl Drop for GuiState {
    fn drop(&mut self) {
        self.stop_local_server();
    }
}

impl GuiState {
    pub fn new(config: AgentConfig, startup_notice: Option<String>) -> Self {
        Self::with_language(config, startup_notice, UiLanguage::default())
    }

    pub fn with_language(
        config: AgentConfig,
        startup_notice: Option<String>,
        language: UiLanguage,
    ) -> Self {
        let registry = ToolRegistry::with_defaults();
        let workspace_input = config.workspace_root.display().to_string();
        let initial_ws_status = WorkspaceStatus::check(&workspace_input);
        let default_bind = env::var("LEUILD_SERVER_BIND")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_BIND.to_string());
        let default_token = env::var("LEUILD_SERVER_TOKEN")
            .ok()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();

        Self {
            cached_ws_path: workspace_input.clone(),
            cached_ws_status: initial_ws_status,
            workspace_input,
            agent_name_input: config.agent_name,
            protocol: config.protocol,
            api_base_url_input: config.api_base_url.unwrap_or_default(),
            api_key_input: config.api_key.unwrap_or_default(),
            show_api_key: false,
            model_name: config.model,
            timeout_secs: config.timeout_secs.max(1),
            max_tokens: config.max_tokens.max(1),
            max_steps: config.max_steps.clamp(1, MAX_ALLOWED_STEPS),
            verbose: config.verbose,
            dark_mode: false,
            language,
            server_bind_input: default_bind,
            server_token_input: default_token,
            show_server_token: false,
            task_input: String::new(),
            banner_notice: startup_notice,
            entries: Vec::new(),
            tool_specs: registry.specs(),
            next_entry_id: 1,
            in_flight: None,
            server_handle: None,
            needs_input_focus: true,
            last_copied_entry_id: None,
        }
    }

    pub fn toggle_language(&mut self) {
        self.language = self.language.toggle();
    }

    /// Switches active API protocol and updates the model field if it still held
    /// the previous protocol's default model.
    pub fn set_protocol(&mut self, next: ApiProtocol) {
        if self.protocol == next {
            return;
        }
        let prev_default_model = self.protocol.default_model();
        self.protocol = next;
        if self.model_name.trim().is_empty() || self.model_name.trim() == prev_default_model {
            self.model_name = next.default_model().to_string();
        }
    }

    pub fn is_running(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn in_flight_prompt(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|run| run.prompt.as_str())
    }

    pub fn is_server_running(&self) -> bool {
        self.server_handle
            .as_ref()
            .is_some_and(ServerHandle::is_running)
    }

    pub fn server_url(&self) -> Option<String> {
        self.server_handle.as_ref().map(ServerHandle::base_url)
    }

    /// Starts the local HTTP/1.1 API server using the current sidebar settings.
    pub fn start_local_server(&mut self) {
        if self.is_server_running() {
            return;
        }
        self.banner_notice = None;
        let agent_config = match self.build_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.banner_notice = Some(err.to_string());
                return;
            }
        };
        let auth_token = {
            let trimmed = self.server_token_input.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let server_cfg = ServerConfig {
            bind_addr: self.server_bind_input.trim().to_string(),
            auth_token,
            agent_config,
        };
        match start_server(server_cfg) {
            Ok(handle) => {
                self.server_handle = Some(handle);
            }
            Err(err) => {
                self.banner_notice = Some(err.to_string());
            }
        }
    }

    /// Stops the local HTTP API server and releases its listening port.
    pub fn stop_local_server(&mut self) {
        if let Some(mut handle) = self.server_handle.take() {
            handle.stop();
        }
    }

    /// Returns cached workspace health, re-checking the filesystem only when
    /// `workspace_input` changes to avoid per-frame blocking `stat` syscalls.
    pub fn workspace_status(&mut self) -> WorkspaceStatus {
        if self.workspace_input != self.cached_ws_path {
            self.refresh_workspace_status();
        }
        self.cached_ws_status
    }

    /// Forces a fresh filesystem check for the current `workspace_input`.
    pub fn refresh_workspace_status(&mut self) -> WorkspaceStatus {
        self.cached_ws_path = self.workspace_input.clone();
        self.cached_ws_status = WorkspaceStatus::check(&self.workspace_input);
        self.cached_ws_status
    }

    pub fn build_config(&self) -> crate::Result<AgentConfig> {
        let base_url = {
            let trimmed = self.api_base_url_input.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let api_key = {
            let trimmed = self.api_key_input.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let config = AgentConfig {
            agent_name: self.agent_name_input.trim().to_string(),
            workspace_root: PathBuf::from(self.workspace_input.trim()),
            max_steps: self.max_steps,
            protocol: self.protocol,
            api_base_url: base_url,
            api_key,
            model: self.model_name.trim().to_string(),
            timeout_secs: self.timeout_secs.clamp(1, MAX_TIMEOUT_SECS),
            max_tokens: self.max_tokens.clamp(1, MAX_ALLOWED_TOKENS),
            verbose: self.verbose,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn clear_history(&mut self) {
        self.entries.clear();
        self.banner_notice = None;
        self.last_copied_entry_id = None;
    }

    pub fn reset_workspace_to_cwd(&mut self) {
        if let Ok(cwd) = env::current_dir() {
            self.workspace_input = cwd.display().to_string();
            self.refresh_workspace_status();
        }
    }

    /// Runs the built-in `doctor` diagnostic on a background worker thread so
    /// unreachable paths never stall the UI thread.
    pub fn run_doctor(&mut self, repaint_ctx: Option<egui::Context>) {
        if self.is_running() {
            return;
        }
        self.refresh_workspace_status();
        let config = match self.build_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.push_entry("doctor".to_string(), EntryOutcome::Error(err.to_string()));
                return;
            }
        };

        self.spawn_worker("doctor".to_string(), repaint_ctx, move || {
            let mut buf = Vec::new();
            match cli::dispatch(Command::Doctor, config, &mut buf) {
                Ok(()) => EntryOutcome::Success {
                    answer: String::from_utf8_lossy(&buf).trim_end().to_string(),
                    steps: Vec::new(),
                },
                Err(err) => {
                    let partial = String::from_utf8_lossy(&buf).trim_end().to_string();
                    let msg = if partial.is_empty() {
                        err.to_string()
                    } else {
                        format!("{partial}\n\nerror: {err}")
                    };
                    EntryOutcome::Error(msg)
                }
            }
        });
    }

    /// Submits `prompt` on a background thread using the active protocol/provider.
    pub fn submit_task(&mut self, prompt: String, repaint_ctx: Option<egui::Context>) {
        if self.is_running() {
            return;
        }

        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            self.banner_notice = Some(
                self.language
                    .text("Task prompt must not be empty.", "任务提示词不能为空。")
                    .to_string(),
            );
            return;
        }

        self.banner_notice = None;
        self.refresh_workspace_status();
        let config = match self.build_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.push_entry(trimmed, EntryOutcome::Error(err.to_string()));
                return;
            }
        };

        let worker_prompt = trimmed.clone();
        self.spawn_worker(trimmed, repaint_ctx, move || {
            let outcome = DynamicProvider::from_config(&config)
                .and_then(|provider| Agent::new(config, provider, ToolRegistry::with_defaults()))
                .and_then(|agent| agent.run(&worker_prompt));
            match outcome {
                Ok(report) => EntryOutcome::Success {
                    answer: report.final_answer,
                    steps: report.steps,
                },
                Err(err) => EntryOutcome::Error(err.to_string()),
            }
        });
    }

    fn spawn_worker<F>(&mut self, prompt: String, repaint_ctx: Option<egui::Context>, job: F)
    where
        F: FnOnce() -> EntryOutcome + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("leuild-agent-worker".to_string())
            .spawn(move || {
                let outcome = job();
                let _ = tx.send(outcome);
                if let Some(ctx) = repaint_ctx {
                    ctx.request_repaint();
                }
            });

        match spawned {
            Ok(_) => {
                self.in_flight = Some(InFlightRun { prompt, rx });
            }
            Err(err) => {
                self.push_entry(
                    prompt,
                    EntryOutcome::Error(format!("failed to spawn agent worker thread: {err}")),
                );
            }
        }
    }

    /// Polls any in-flight background agent run and records its result once ready.
    pub fn poll_worker(&mut self) -> bool {
        let Some(run) = self.in_flight.as_ref() else {
            return false;
        };

        match run.rx.try_recv() {
            Ok(outcome) => {
                let prompt = self
                    .in_flight
                    .take()
                    .map(|r| r.prompt)
                    .unwrap_or_default();
                self.push_entry(prompt, outcome);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                let prompt = self
                    .in_flight
                    .take()
                    .map(|r| r.prompt)
                    .unwrap_or_default();
                self.push_entry(
                    prompt,
                    EntryOutcome::Error("background agent worker exited unexpectedly".to_string()),
                );
                true
            }
        }
    }

    fn push_entry(&mut self, prompt: String, outcome: EntryOutcome) {
        let id = self.next_entry_id;
        self.next_entry_id += 1;
        self.entries.push(TranscriptEntry {
            id,
            prompt,
            outcome,
        });
    }
}

fn localized_tool_description<'a>(spec: &'a ToolSpec, lang: UiLanguage) -> &'a str {
    if lang == UiLanguage::En {
        return &spec.description;
    }
    match spec.name.as_str() {
        "echo" => "回显输入文本，用于验证工具链路",
        "read_file" => "读取工作区根目录内的 UTF-8 文本文件",
        "workspace_info" => "巡检工作区顶层文件与目录",
        _ => &spec.description,
    }
}

#[derive(Clone, Copy)]
struct Palette {
    canvas_bg: Color32,
    sidebar_bg: Color32,
    chrome_bg: Color32,
    input_bg: Color32,
    code_bg: Color32,
    border: Color32,
    ink_primary: Color32,
    ink_secondary: Color32,
    accent: Color32,
    accent_hover: Color32,
    accent_ink: Color32,
    ok_ink: Color32,
    error_bg: Color32,
    error_border: Color32,
    error_ink: Color32,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                canvas_bg: Color32::from_rgb(0x15, 0x18, 0x16),
                sidebar_bg: Color32::from_rgb(0x1C, 0x20, 0x1D),
                chrome_bg: Color32::from_rgb(0x19, 0x1D, 0x1A),
                input_bg: Color32::from_rgb(0x11, 0x14, 0x12),
                code_bg: Color32::from_rgb(0x1D, 0x22, 0x1F),
                border: Color32::from_rgb(0x2E, 0x35, 0x30),
                ink_primary: Color32::from_rgb(0xEC, 0xEF, 0xE9),
                ink_secondary: Color32::from_rgb(0x9B, 0xA5, 0x9F),
                accent: Color32::from_rgb(0x14, 0xB8, 0xA6),
                accent_hover: Color32::from_rgb(0x0D, 0x94, 0x88),
                accent_ink: Color32::from_rgb(0x06, 0x24, 0x20),
                ok_ink: Color32::from_rgb(0x4A, 0xDE, 0x80),
                error_bg: Color32::from_rgb(0x2B, 0x15, 0x16),
                error_border: Color32::from_rgb(0xF8, 0x71, 0x71),
                error_ink: Color32::from_rgb(0xFC, 0xA5, 0xA5),
            }
        } else {
            Self {
                canvas_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                sidebar_bg: Color32::from_rgb(0xF3, 0xF4, 0xF1),
                chrome_bg: Color32::from_rgb(0xF8, 0xF9, 0xF7),
                input_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                code_bg: Color32::from_rgb(0xF5, 0xF6, 0xF3),
                border: Color32::from_rgb(0xD8, 0xDD, 0xD6),
                ink_primary: Color32::from_rgb(0x1B, 0x20, 0x1D),
                ink_secondary: Color32::from_rgb(0x56, 0x60, 0x5A),
                accent: Color32::from_rgb(0x0F, 0x76, 0x6E),
                accent_hover: Color32::from_rgb(0x11, 0x5E, 0x59),
                accent_ink: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                ok_ink: Color32::from_rgb(0x16, 0x65, 0x34),
                error_bg: Color32::from_rgb(0xFE, 0xF2, 0xF2),
                error_border: Color32::from_rgb(0xB4, 0x23, 0x18),
                error_ink: Color32::from_rgb(0x99, 0x1B, 0x1B),
            }
        }
    }
}

struct DesktopApp {
    state: GuiState,
    applied_dark_mode: Option<bool>,
}

impl DesktopApp {
    fn new(config: AgentConfig, startup_notice: Option<String>, language: UiLanguage) -> Self {
        Self {
            state: GuiState::with_language(config, startup_notice, language),
            applied_dark_mode: None,
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.applied_dark_mode == Some(self.state.dark_mode) {
            return;
        }

        let p = Palette::for_mode(self.state.dark_mode);
        let mut visuals = if self.state.dark_mode {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };

        visuals.panel_fill = p.canvas_bg;
        visuals.window_fill = p.canvas_bg;
        visuals.extreme_bg_color = p.input_bg;
        visuals.override_text_color = Some(p.ink_primary);
        visuals.selection.bg_fill = p.accent.gamma_multiply(0.22);
        visuals.selection.stroke = Stroke::new(1.0, p.accent);

        visuals.widgets.noninteractive.bg_fill = p.chrome_bg;
        visuals.widgets.noninteractive.weak_bg_fill = p.chrome_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(2);

        visuals.widgets.inactive.bg_fill = p.input_bg;
        visuals.widgets.inactive.weak_bg_fill = p.chrome_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, p.ink_primary);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(2);

        visuals.widgets.hovered.bg_fill = p.code_bg;
        visuals.widgets.hovered.weak_bg_fill = p.code_bg;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, p.ink_primary);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(2);

        visuals.widgets.active.bg_fill = p.code_bg;
        visuals.widgets.active.weak_bg_fill = p.code_bg;
        visuals.widgets.active.bg_stroke = Stroke::new(1.5, p.accent);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, p.ink_primary);
        visuals.widgets.active.corner_radius = CornerRadius::same(2);

        ctx.set_visuals(visuals);

        let mut style = (*ctx.global_style()).clone();
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(10.0, 6.0);
        ctx.set_global_style(style);

        self.applied_dark_mode = Some(self.state.dark_mode);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let clear_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::L);
        let doctor_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::F5);
        let (clear_pressed, doctor_pressed) = ctx.input_mut(|input| {
            let clear = input.consume_shortcut(&clear_shortcut);
            let doctor = input.consume_shortcut(&doctor_shortcut);
            (clear, doctor)
        });

        if clear_pressed && !self.state.is_running() && !self.state.entries.is_empty() {
            self.state.clear_history();
        }
        if doctor_pressed && !self.state.is_running() {
            self.state.run_doctor(Some(ctx.clone()));
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui, p: Palette) -> (bool, bool) {
        let frame = egui::Frame::new()
            .fill(p.chrome_bg)
            .inner_margin(Margin::symmetric(16, 10));

        let ctx = ui.ctx().clone();
        let lang = self.state.language;
        let mut theme_toggled = false;
        let mut lang_toggled = false;
        egui::Panel::top("header_bar")
            .frame(frame)
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let lang_hover = lang.text(
                        "Switch UI language to Simplified Chinese",
                        "切换界面语言为英文",
                    );
                    if ui
                        .button(lang.switch_button_label())
                        .on_hover_text(lang_hover)
                        .clicked()
                    {
                        self.state.toggle_language();
                        lang_toggled = true;
                    }

                    let theme_label = if self.state.dark_mode {
                        lang.text("Light", "浅色")
                    } else {
                        lang.text("Dark", "深色")
                    };
                    if ui.button(theme_label).clicked() {
                        self.state.dark_mode = !self.state.dark_mode;
                        theme_toggled = true;
                    }

                    if ui
                        .add_enabled(
                            !self.state.is_running() && !self.state.entries.is_empty(),
                            egui::Button::new(lang.text("Clear", "清空")),
                        )
                        .on_hover_text(lang.text(
                            "Clear execution history (Ctrl+L)",
                            "清空执行记录 (Ctrl+L)",
                        ))
                        .clicked()
                    {
                        self.state.clear_history();
                    }

                    if ui
                        .add_enabled(
                            !self.state.is_running(),
                            egui::Button::new(lang.text("Doctor", "体检")),
                        )
                        .on_hover_text(lang.text(
                            "Validate configuration and workspace (F5)",
                            "校验配置与工作区目录 (F5)",
                        ))
                        .clicked()
                    {
                        self.state.run_doctor(Some(ctx.clone()));
                    }

                    let (status_text, status_color) = if self.state.is_running() {
                        (lang.text("Running...", "运行中..."), p.accent)
                    } else {
                        (lang.text("Ready", "就绪"), p.ok_ink)
                    };
                    ui.label(
                        RichText::new(status_text)
                            .size(12.0)
                            .strong()
                            .color(status_color),
                    );

                    if let Some(url) = self.state.server_url() {
                        ui.label(
                            RichText::new("API ON")
                                .monospace()
                                .size(11.5)
                                .strong()
                                .color(p.accent),
                        )
                        .on_hover_text(url);
                    }

                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("leuild-Builder")
                                .size(16.0)
                                .strong()
                                .color(p.ink_primary),
                        );
                        ui.label(
                            RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(12.0)
                                .monospace()
                                .color(p.ink_secondary),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "· {} / {}",
                                    self.state.protocol.as_str(),
                                    self.state.model_name
                                ))
                                .size(12.0)
                                .color(p.ink_secondary),
                            )
                            .truncate(),
                        );
                    });
                });
            });
        (theme_toggled, lang_toggled)
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, p: Palette) {
        let frame = egui::Frame::new()
            .fill(p.sidebar_bg)
            .inner_margin(Margin::symmetric(14, 14));

        let ctx = ui.ctx().clone();
        let lang = self.state.language;
        egui::Panel::left("workbench_rail")
            .resizable(true)
            .default_size(292.0)
            .min_size(245.0)
            .max_size(400.0)
            .frame(frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    section_heading(ui, lang.text("WORKSPACE", "工作区"), p);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.state.workspace_input)
                            .desired_width(f32::INFINITY)
                            .hint_text(lang.text("Workspace directory path", "工作区目录路径")),
                    );

                    let ws_status = self.state.workspace_status();
                    let status_color = match ws_status {
                        WorkspaceStatus::Ready => p.ok_ink,
                        _ => p.error_ink,
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("● {}", ws_status.label(lang)))
                                .size(12.0)
                                .color(status_color),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button(lang.text("Use CWD", "当前目录"))
                                .on_hover_text(lang.text(
                                    "Reset workspace to current directory",
                                    "重置为当前工作目录",
                                ))
                                .clicked()
                            {
                                self.state.reset_workspace_to_cwd();
                            }
                        });
                    });

                    hairline(ui, p);

                    section_heading(ui, lang.text("API PROVIDER", "模型接口"), p);
                    let mut chosen = self.state.protocol;
                    egui::ComboBox::from_id_salt("protocol_selector")
                        .width(ui.available_width())
                        .selected_text(protocol_label(chosen, lang))
                        .show_ui(ui, |ui| {
                            for proto in ApiProtocol::ALL {
                                ui.selectable_value(&mut chosen, proto, protocol_label(proto, lang));
                            }
                        });
                    if chosen != self.state.protocol {
                        self.state.set_protocol(chosen);
                    }

                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(lang.text("Model", "模型名称"))
                            .size(12.0)
                            .color(p.ink_secondary),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.state.model_name)
                            .desired_width(f32::INFINITY)
                            .hint_text(self.state.protocol.default_model()),
                    );

                    if self.state.protocol.is_remote() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(lang.text("Base URL (optional)", "接口地址（可选）"))
                                .size(12.0)
                                .color(p.ink_secondary),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.state.api_base_url_input)
                                .desired_width(f32::INFINITY)
                                .hint_text(self.state.protocol.default_base_url()),
                        );

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(lang.text("API Key", "API 密钥"))
                                    .size(12.0)
                                    .color(p.ink_secondary),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let toggle_txt = if self.state.show_api_key {
                                        lang.text("Hide", "隐藏")
                                    } else {
                                        lang.text("Show", "显示")
                                    };
                                    if ui.small_button(toggle_txt).clicked() {
                                        self.state.show_api_key = !self.state.show_api_key;
                                    }
                                },
                            );
                        });
                        ui.add(
                            egui::TextEdit::singleline(&mut self.state.api_key_input)
                                .password(!self.state.show_api_key)
                                .desired_width(f32::INFINITY)
                                .hint_text(lang.text("Never saved to disk", "仅内存保存，不落盘")),
                        );
                    }

                    hairline(ui, p);

                    section_heading(ui, lang.text("LOCAL API SERVER", "本地服务接口"), p);
                    let server_running = self.state.is_server_running();
                    ui.label(
                        RichText::new(lang.text("Bind address", "监听地址"))
                            .size(12.0)
                            .color(p.ink_secondary),
                    );
                    ui.add_enabled(
                        !server_running,
                        egui::TextEdit::singleline(&mut self.state.server_bind_input)
                            .desired_width(f32::INFINITY)
                            .hint_text(DEFAULT_SERVER_BIND),
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(lang.text("Bearer token (optional)", "鉴权令牌（可选）"))
                                .size(12.0)
                                .color(p.ink_secondary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let toggle_txt = if self.state.show_server_token {
                                lang.text("Hide", "隐藏")
                            } else {
                                lang.text("Show", "显示")
                            };
                            if ui.small_button(toggle_txt).clicked() {
                                self.state.show_server_token = !self.state.show_server_token;
                            }
                        });
                    });
                    ui.add_enabled(
                        !server_running,
                        egui::TextEdit::singleline(&mut self.state.server_token_input)
                            .password(!self.state.show_server_token)
                            .desired_width(f32::INFINITY)
                            .hint_text(lang.text("Empty = loopback open", "留空仅限本机免鉴权")),
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if server_running {
                            if ui.button(lang.text("Stop Server", "停止服务")).clicked() {
                                self.state.stop_local_server();
                            }
                            if let Some(url) = self.state.server_url() {
                                if ui.small_button(lang.text("Copy URL", "复制地址")).clicked() {
                                    ui.ctx().copy_text(url);
                                }
                            }
                        } else if ui.button(lang.text("Start Server", "启动服务")).clicked() {
                            self.state.start_local_server();
                        }
                    });
                    if let Some(url) = self.state.server_url() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("● {url}"))
                                    .monospace()
                                    .size(11.5)
                                    .color(p.ok_ink),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.label(
                            RichText::new(lang.text("○ Stopped", "○ 未启动"))
                                .size(11.5)
                                .color(p.ink_secondary),
                        );
                    }

                    hairline(ui, p);

                    section_heading(ui, lang.text("PARAMETERS", "运行参数"), p);
                    ui.label(
                        RichText::new(lang.text("Agent name", "Agent 名称"))
                            .size(12.0)
                            .color(p.ink_secondary),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.state.agent_name_input)
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(lang.text("Max steps", "最大步数"))
                                .size(12.0)
                                .color(p.ink_secondary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.state.max_steps)
                                    .range(1..=MAX_ALLOWED_STEPS)
                                    .speed(0.2),
                            );
                        });
                    });

                    ui.checkbox(
                        &mut self.state.verbose,
                        lang.text("Show step trace (verbose)", "显示步骤轨迹 (verbose)"),
                    );

                    hairline(ui, p);

                    section_heading(ui, lang.text("QUICK DIRECTIVES", "快捷指令"), p);
                    let disabled = self.state.is_running();
                    for (directive, desc_en, desc_zh) in [
                        ("/workspace", "List top-level entries", "列出工作区顶层条目"),
                        (
                            "/read Cargo.toml",
                            "Read Cargo.toml safely",
                            "安全读取 Cargo.toml",
                        ),
                        (
                            "/echo hello agent",
                            "Test echo tool loop",
                            "测试 echo 工具调用链路",
                        ),
                    ] {
                        let resp = ui.add_enabled(
                            !disabled,
                            egui::Button::new(RichText::new(directive).monospace().size(12.5))
                                .min_size(Vec2::new(ui.available_width(), 28.0)),
                        );
                        if resp.on_hover_text(lang.text(desc_en, desc_zh)).clicked() {
                            self.state
                                .submit_task(directive.to_string(), Some(ctx.clone()));
                        }
                    }

                    hairline(ui, p);

                    let tools_title = match lang {
                        UiLanguage::En => {
                            format!("REGISTERED TOOLS ({})", self.state.tool_specs.len())
                        }
                        UiLanguage::Zh => format!("已注册工具 ({})", self.state.tool_specs.len()),
                    };
                    section_heading(ui, &tools_title, p);
                    for spec in &self.state.tool_specs {
                        ui.label(
                            RichText::new(&spec.name)
                                .monospace()
                                .strong()
                                .size(12.5)
                                .color(p.ink_primary),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(localized_tool_description(spec, lang))
                                    .size(11.5)
                                    .color(p.ink_secondary),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                    }
                });
            });
    }

    fn render_composer(&mut self, ui: &mut egui::Ui, p: Palette) {
        let frame = egui::Frame::new()
            .fill(p.chrome_bg)
            .inner_margin(Margin::symmetric(18, 12));

        let ctx = ui.ctx().clone();
        let lang = self.state.language;
        egui::Panel::bottom("task_composer")
            .frame(frame)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(lang.text("Task prompt", "任务输入"))
                            .size(12.0)
                            .strong()
                            .color(p.ink_secondary),
                    );
                    if ui.available_width() >= 220.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(lang.text(
                                    "Enter run · F5 doctor · Ctrl+L clear",
                                    "Enter 运行 · F5 体检 · Ctrl+L 清空",
                                ))
                                .size(11.5)
                                .color(p.ink_secondary),
                            );
                        });
                    }
                });

                ui.add_space(4.0);

                let mut trigger_run = false;
                let can_submit =
                    !self.state.is_running() && !self.state.task_input.trim().is_empty();

                ui.horizontal(|ui| {
                    let button_width = 96.0;
                    let input_width = (ui.available_width() - button_width - 10.0).max(160.0);
                    let edit = egui::TextEdit::singleline(&mut self.state.task_input)
                        .desired_width(input_width)
                        .min_size(Vec2::new(input_width, 32.0))
                        .hint_text(lang.text(
                            "Type /workspace, /read README.md, /echo hello, or any task...",
                            "输入 /workspace、/read README.md、/echo 你好 或任意任务...",
                        ));
                    let resp = ui.add(edit);

                    if self.state.needs_input_focus {
                        resp.request_focus();
                        self.state.needs_input_focus = false;
                    }

                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if can_submit {
                            trigger_run = true;
                        }
                        resp.request_focus();
                    }

                    let btn_text = if self.state.is_running() {
                        lang.text("Running...", "运行中...")
                    } else {
                        lang.text("Run", "运行")
                    };
                    let (btn_fg, btn_fill, btn_stroke) = if can_submit {
                        (p.accent_ink, p.accent, p.accent_hover)
                    } else {
                        (p.ink_secondary, p.code_bg, p.border)
                    };
                    let run_btn = egui::Button::new(
                        RichText::new(btn_text).strong().size(13.5).color(btn_fg),
                    )
                    .fill(btn_fill)
                    .stroke(Stroke::new(1.0, btn_stroke))
                    .corner_radius(CornerRadius::same(2))
                    .min_size(Vec2::new(button_width, 32.0));

                    if ui.add_enabled(can_submit, run_btn).clicked() {
                        trigger_run = true;
                        resp.request_focus();
                    }
                });

                if trigger_run {
                    let prompt = std::mem::take(&mut self.state.task_input);
                    self.state.submit_task(prompt, Some(ctx));
                }
            });
    }

    fn render_canvas(&mut self, ui: &mut egui::Ui, p: Palette) {
        let frame = egui::Frame::new()
            .fill(p.canvas_bg)
            .inner_margin(Margin::symmetric(24, 18));

        let ctx = ui.ctx().clone();
        let lang = self.state.language;
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if let Some(notice) = self.state.banner_notice.clone() {
                egui::Frame::new()
                    .fill(p.error_bg)
                    .stroke(Stroke::new(1.0, p.error_border))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                            if ui.small_button(lang.text("Dismiss", "关闭")).clicked() {
                                self.state.banner_notice = None;
                            }
                            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(notice).size(12.5).color(p.error_ink),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    });
                ui.add_space(12.0);
            }

            if self.state.entries.is_empty() && !self.state.is_running() {
                self.render_empty_state(ui, p, ctx);
                return;
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let show_trace = self.state.verbose;
                    let last_copied = self.state.last_copied_entry_id;
                    let mut copied_event: Option<(usize, String)> = None;

                    for (idx, entry) in self.state.entries.iter().enumerate() {
                        if idx > 0 {
                            hairline(ui, p);
                        }
                        render_entry(
                            ui,
                            entry,
                            show_trace,
                            last_copied,
                            lang,
                            p,
                            &mut copied_event,
                        );
                    }

                    if let Some((entry_id, text)) = copied_event {
                        ui.ctx().copy_text(text);
                        self.state.last_copied_entry_id = Some(entry_id);
                    }

                    if let Some(active_prompt) = self.state.in_flight_prompt() {
                        if !self.state.entries.is_empty() {
                            hairline(ui, p);
                        }
                        let running_line = match lang {
                            UiLanguage::En => format!("Running task: {active_prompt}"),
                            UiLanguage::Zh => format!("正在执行任务：{active_prompt}"),
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("●").size(12.0).color(p.accent));
                            ui.label(
                                RichText::new(running_line)
                                    .size(13.5)
                                    .strong()
                                    .color(p.ink_primary),
                            );
                        });
                    }
                });
        });
    }

    fn render_empty_state(&mut self, ui: &mut egui::Ui, p: Palette, ctx: egui::Context) {
        let lang = self.state.language;
        ui.add_space(28.0);
        ui.label(
            RichText::new(lang.text("Working Agent Workbench", "工作型 Agent 工作台"))
                .size(24.0)
                .strong()
                .color(p.ink_primary),
        );
        ui.add_space(6.0);
        ui.add(
            egui::Label::new(
                RichText::new(lang.text(
                    "Run offline tools or connect an OpenAI-compatible, Gemini, or Anthropic API in the left rail. You can also expose a local HTTP API server.",
                    "可在离线模式下运行内置工具，或在左侧接入 OpenAI 兼容、Gemini 或 Anthropic 模型接口，也可一键启动本地 HTTP API 服务。",
                ))
                .size(13.5)
                .color(p.ink_secondary),
            )
            .wrap(),
        );

        ui.add_space(18.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(
                    RichText::new(lang.text(
                        "Inspect Workspace (/workspace)",
                        "巡检工作区 (/workspace)",
                    ))
                    .size(13.0),
                )
                .clicked()
            {
                self.state
                    .submit_task("/workspace".to_string(), Some(ctx.clone()));
            }
            if ui
                .button(
                    RichText::new(lang.text(
                        "Read Cargo.toml (/read Cargo.toml)",
                        "读取 Cargo.toml (/read Cargo.toml)",
                    ))
                    .size(13.0),
                )
                .clicked()
            {
                self.state
                    .submit_task("/read Cargo.toml".to_string(), Some(ctx.clone()));
            }
            if ui
                .button(
                    RichText::new(lang.text("Run Doctor Check (F5)", "运行环境体检 (F5)"))
                        .size(13.0),
                )
                .clicked()
            {
                self.state.run_doctor(Some(ctx.clone()));
            }
        });

        ui.add_space(22.0);
        hairline(ui, p);
        ui.label(
            RichText::new(lang.text("LOCAL HTTP API ROUTES", "本地 HTTP API 路由"))
                .size(11.0)
                .strong()
                .color(p.ink_secondary),
        );
        ui.add_space(6.0);
        for (route, detail_en, detail_zh) in [
            ("GET /health", "Liveness and active model/workspace status", "存活探测与当前模型/工作区状态"),
            ("GET /tools", "List registered tools and JSON Schemas", "列出已注册工具及 JSON Schema"),
            ("GET /v1/config", "Redacted runtime configuration summary", "查看脱敏后的当前运行配置"),
            ("POST /run", "Execute an agent task with JSON {\"task\": \"...\"}", "提交 JSON {\"task\": \"...\"} 执行任务"),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(route)
                        .monospace()
                        .strong()
                        .size(12.5)
                        .color(p.accent),
                );
                ui.label(
                    RichText::new(lang.text(detail_en, detail_zh))
                        .size(12.5)
                        .color(p.ink_secondary),
                );
            });
        }
    }
}

impl eframe::App for DesktopApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_theme(&ctx);
        self.state.poll_worker();
        self.handle_shortcuts(&ctx);

        let initial_palette = Palette::for_mode(self.state.dark_mode);
        let (theme_toggled, lang_toggled) = self.render_header(ui, initial_palette);
        if theme_toggled {
            self.apply_theme(&ctx);
        }
        if theme_toggled || lang_toggled {
            ctx.request_repaint();
        }
        let p = Palette::for_mode(self.state.dark_mode);
        self.render_sidebar(ui, p);
        self.render_composer(ui, p);
        self.render_canvas(ui, p);
    }
}

fn render_entry(
    ui: &mut egui::Ui,
    entry: &TranscriptEntry,
    show_trace: bool,
    last_copied_entry_id: Option<usize>,
    lang: UiLanguage,
    p: Palette,
    copied_event: &mut Option<(usize, String)>,
) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        let copy_text = match &entry.outcome {
            EntryOutcome::Success { answer, .. } => answer.clone(),
            EntryOutcome::Error(err) => err.clone(),
        };
        let copy_label = if last_copied_entry_id == Some(entry.id) {
            lang.text("Copied", "已复制")
        } else {
            lang.text("Copy", "复制")
        };
        if ui.small_button(copy_label).clicked() {
            *copied_event = Some((entry.id, copy_text));
        }

        match &entry.outcome {
            EntryOutcome::Success { steps, .. } => {
                let meta = match (lang, steps.len()) {
                    (UiLanguage::En, 0) => "OK".to_string(),
                    (UiLanguage::En, 1) => "1 step · OK".to_string(),
                    (UiLanguage::En, n) => format!("{n} steps · OK"),
                    (UiLanguage::Zh, 0) => "完成".to_string(),
                    (UiLanguage::Zh, n) => format!("{n} 步 · 完成"),
                };
                ui.label(RichText::new(meta).size(12.0).color(p.ok_ink));
            }
            EntryOutcome::Error(_) => {
                ui.label(
                    RichText::new(lang.text("Error", "错误"))
                        .size(12.0)
                        .strong()
                        .color(p.error_ink),
                );
            }
        }

        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("#{}  {}", entry.id, entry.prompt))
                        .size(14.0)
                        .strong()
                        .color(p.ink_primary),
                )
                .wrap(),
            );
        });
    });

    ui.add_space(6.0);

    match &entry.outcome {
        EntryOutcome::Success { answer, steps } => {
            if show_trace && !steps.is_empty() {
                egui::Frame::new()
                    .fill(p.chrome_bg)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        for step in steps {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("[step {}] {}", step.step, step.action))
                                        .monospace()
                                        .size(11.5)
                                        .color(p.accent),
                                )
                                .wrap(),
                            );
                        }
                    });
                ui.add_space(6.0);
            }

            egui::Frame::new()
                .fill(p.code_bg)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(answer)
                                .monospace()
                                .size(12.5)
                                .color(p.ink_primary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
        }
        EntryOutcome::Error(message) => {
            egui::Frame::new()
                .fill(p.error_bg)
                .stroke(Stroke::new(1.0, p.error_border))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(message)
                                .monospace()
                                .size(12.5)
                                .color(p.error_ink),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
        }
    }
}

fn section_heading(ui: &mut egui::Ui, title: &str, p: Palette) {
    ui.label(
        RichText::new(title)
            .size(11.0)
            .strong()
            .color(p.ink_secondary),
    );
    ui.add_space(4.0);
}

fn hairline(ui: &mut egui::Ui, p: Palette) {
    ui.add_space(8.0);
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, p.border),
    );
    ui.add_space(8.0);
}

/// Launches the native desktop GUI window with the default language (English).
pub fn launch(config: AgentConfig, startup_notice: Option<String>) -> crate::Result<()> {
    launch_with_language(config, startup_notice, UiLanguage::default())
}

/// Launches the native desktop GUI window with an explicit initial [`UiLanguage`].
pub fn launch_with_language(
    config: AgentConfig,
    startup_notice: Option<String>,
    language: UiLanguage,
) -> crate::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("leuild-Builder v{}", env!("CARGO_PKG_VERSION")))
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([780.0, 520.0]),
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        "leuild-Builder",
        options,
        Box::new(move |_cc| Ok(Box::new(DesktopApp::new(config, startup_notice, language)))),
    )
    .map_err(|err| AgentError::Config(format!("failed to start desktop UI: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_for_worker(state: &mut GuiState) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.is_running() && Instant::now() < deadline {
            if state.poll_worker() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ui_language_parses_toggles_and_localizes_labels() {
        assert_eq!(UiLanguage::default(), UiLanguage::En);
        assert_eq!(UiLanguage::parse("en"), Some(UiLanguage::En));
        assert_eq!(UiLanguage::parse("zh-CN.UTF-8"), Some(UiLanguage::Zh));
        assert_eq!(UiLanguage::parse("中文"), Some(UiLanguage::Zh));
        assert_eq!(UiLanguage::parse("fr"), None);

        assert_eq!(UiLanguage::En.toggle(), UiLanguage::Zh);
        assert_eq!(UiLanguage::Zh.toggle(), UiLanguage::En);
        assert_eq!(UiLanguage::En.switch_button_label(), "中文");
        assert_eq!(UiLanguage::Zh.switch_button_label(), "EN");
        assert_eq!(
            WorkspaceStatus::Ready.label(UiLanguage::En),
            "Ready (directory)"
        );
        assert_eq!(
            WorkspaceStatus::Ready.label(UiLanguage::Zh),
            "就绪（目录有效）"
        );
    }

    #[test]
    fn protocol_switch_updates_default_model_and_local_server_starts_stops() {
        let mut state = GuiState::new(AgentConfig::default(), None);
        assert_eq!(state.protocol, ApiProtocol::LocalRule);
        assert_eq!(state.model_name, "local-rule-v1");

        state.set_protocol(ApiProtocol::Gemini);
        assert_eq!(state.model_name, "gemini-2.5-flash");

        state.set_protocol(ApiProtocol::Anthropic);
        assert_eq!(state.model_name, "claude-sonnet-4-5");

        state.set_protocol(ApiProtocol::LocalRule);
        assert_eq!(state.model_name, "local-rule-v1");

        state.server_bind_input = "127.0.0.1:0".to_string();
        state.start_local_server();
        assert!(state.is_server_running());
        let url = state.server_url().expect("server should expose URL");

        let resp = ureq::get(&format!("{url}/health"))
            .call()
            .expect("health endpoint should answer");
        assert_eq!(resp.status().as_u16(), 200);

        state.stop_local_server();
        assert!(!state.is_server_running());
    }

    #[test]
    fn gui_state_runs_echo_task_and_clears_history() {
        let mut state = GuiState::new(AgentConfig::default(), None);
        assert!(state.entries.is_empty());
        assert!(!state.is_running());

        state.submit_task("/echo desktop-ok".to_string(), None);
        wait_for_worker(&mut state);

        assert!(!state.is_running());
        assert_eq!(state.entries.len(), 1);
        match &state.entries[0].outcome {
            EntryOutcome::Success { answer, steps } => {
                assert!(answer.contains("desktop-ok"));
                assert_eq!(steps.len(), 2);
            }
            EntryOutcome::Error(err) => panic!("expected success, got error: {err}"),
        }

        state.clear_history();
        assert!(state.entries.is_empty());
    }

    #[test]
    fn gui_state_surfaces_doctor_config_and_blank_prompt_errors() {
        let mut state = GuiState::with_language(
            AgentConfig {
                workspace_root: PathBuf::from("nonexistent_dir_for_gui_test_999"),
                ..AgentConfig::default()
            },
            None,
            UiLanguage::Zh,
        );
        assert_eq!(state.workspace_status(), WorkspaceStatus::Missing);

        state.run_doctor(None);
        wait_for_worker(&mut state);
        assert_eq!(state.entries.len(), 1);
        assert!(matches!(state.entries[0].outcome, EntryOutcome::Error(_)));

        state.submit_task("   ".to_string(), None);
        assert_eq!(state.banner_notice.as_deref(), Some("任务提示词不能为空。"));

        state.toggle_language();
        assert_eq!(state.language, UiLanguage::En);
        state.submit_task("   ".to_string(), None);
        assert_eq!(
            state.banner_notice.as_deref(),
            Some("Task prompt must not be empty.")
        );

        state.agent_name_input = "   ".to_string();
        state.submit_task("/echo hi".to_string(), None);
        assert!(!state.is_running());
        assert_eq!(state.entries.len(), 2);
        assert!(matches!(state.entries[1].outcome, EntryOutcome::Error(_)));
    }

    #[test]
    fn workspace_status_handles_empty_file_and_reset_to_cwd() {
        let mut state = GuiState::new(AgentConfig::default(), None);
        state.workspace_input = "   ".to_string();
        assert_eq!(state.workspace_status(), WorkspaceStatus::Empty);

        state.workspace_input = "Cargo.toml".to_string();
        assert_eq!(state.workspace_status(), WorkspaceStatus::NotDirectory);

        state.reset_workspace_to_cwd();
        assert_eq!(state.workspace_status(), WorkspaceStatus::Ready);
    }
}

use std::env;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

use crate::agent::{Agent, StepRecord};
use crate::cli::{self, Command};
use crate::config::{AgentConfig, MAX_ALLOWED_STEPS};
use crate::error::AgentError;
use crate::provider::{LocalRuleProvider, Provider};
use crate::tools::{ToolRegistry, ToolSpec};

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

    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready (directory)",
            Self::Missing => "Missing path",
            Self::NotDirectory => "Not a directory",
            Self::Empty => "Path is empty",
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
    pub model_name: String,
    pub max_steps: usize,
    pub verbose: bool,
    pub dark_mode: bool,
    pub task_input: String,
    pub banner_notice: Option<String>,
    pub entries: Vec<TranscriptEntry>,
    pub tool_specs: Vec<ToolSpec>,
    next_entry_id: usize,
    in_flight: Option<InFlightRun>,
    needs_input_focus: bool,
    cached_ws_path: String,
    cached_ws_status: WorkspaceStatus,
    last_copied_entry_id: Option<usize>,
}

impl GuiState {
    pub fn new(config: AgentConfig, startup_notice: Option<String>) -> Self {
        let registry = ToolRegistry::with_defaults();
        let workspace_input = config.workspace_root.display().to_string();
        let initial_ws_status = WorkspaceStatus::check(&workspace_input);
        Self {
            cached_ws_path: workspace_input.clone(),
            cached_ws_status: initial_ws_status,
            workspace_input,
            agent_name_input: config.agent_name,
            model_name: config.model,
            max_steps: config.max_steps.clamp(1, MAX_ALLOWED_STEPS),
            verbose: config.verbose,
            dark_mode: false,
            task_input: String::new(),
            banner_notice: startup_notice,
            entries: Vec::new(),
            tool_specs: registry.specs(),
            next_entry_id: 1,
            in_flight: None,
            needs_input_focus: true,
            last_copied_entry_id: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn in_flight_prompt(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|run| run.prompt.as_str())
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
        let config = AgentConfig {
            agent_name: self.agent_name_input.trim().to_string(),
            workspace_root: PathBuf::from(self.workspace_input.trim()),
            max_steps: self.max_steps,
            model: self.model_name.trim().to_string(),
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

    /// Submits `prompt` on a background thread so the UI never blocks.
    pub fn submit_task(&mut self, prompt: String, repaint_ctx: Option<egui::Context>) {
        if self.is_running() {
            return;
        }

        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            self.banner_notice = Some("Task prompt must not be empty.".to_string());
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
            match Agent::new(config, LocalRuleProvider, ToolRegistry::with_defaults())
                .and_then(|agent| agent.run(&worker_prompt))
            {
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
    fn new(config: AgentConfig, startup_notice: Option<String>) -> Self {
        Self {
            state: GuiState::new(config, startup_notice),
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

    fn render_header(&mut self, ui: &mut egui::Ui, p: Palette) -> bool {
        let frame = egui::Frame::new()
            .fill(p.chrome_bg)
            .inner_margin(Margin::symmetric(16, 10));

        let ctx = ui.ctx().clone();
        let mut theme_toggled = false;
        egui::Panel::top("header_bar")
            .frame(frame)
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let theme_label = if self.state.dark_mode {
                        "Light"
                    } else {
                        "Dark"
                    };
                    if ui.button(theme_label).clicked() {
                        self.state.dark_mode = !self.state.dark_mode;
                        theme_toggled = true;
                    }

                    if ui
                        .add_enabled(
                            !self.state.is_running() && !self.state.entries.is_empty(),
                            egui::Button::new("Clear"),
                        )
                        .on_hover_text("Clear execution history (Ctrl+L)")
                        .clicked()
                    {
                        self.state.clear_history();
                    }

                    if ui
                        .add_enabled(!self.state.is_running(), egui::Button::new("Doctor"))
                        .on_hover_text("Validate configuration and workspace (F5)")
                        .clicked()
                    {
                        self.state.run_doctor(Some(ctx.clone()));
                    }

                    let (status_text, status_color) = if self.state.is_running() {
                        ("Running...", p.accent)
                    } else {
                        ("Ready", p.ok_ink)
                    };
                    ui.label(
                        RichText::new(status_text)
                            .size(12.0)
                            .strong()
                            .color(status_color),
                    );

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
                                    LocalRuleProvider.name(),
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
        theme_toggled
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, p: Palette) {
        let frame = egui::Frame::new()
            .fill(p.sidebar_bg)
            .inner_margin(Margin::symmetric(14, 14));

        let ctx = ui.ctx().clone();
        egui::Panel::left("workbench_rail")
            .resizable(true)
            .default_size(286.0)
            .min_size(240.0)
            .max_size(380.0)
            .frame(frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    section_heading(ui, "WORKSPACE", p);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.state.workspace_input)
                            .desired_width(f32::INFINITY)
                            .hint_text("Workspace directory path"),
                    );

                    let ws_status = self.state.workspace_status();
                    let status_color = match ws_status {
                        WorkspaceStatus::Ready => p.ok_ink,
                        _ => p.error_ink,
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("● {}", ws_status.label()))
                                .size(12.0)
                                .color(status_color),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("Use CWD")
                                .on_hover_text("Reset workspace to current directory")
                                .clicked()
                            {
                                self.state.reset_workspace_to_cwd();
                            }
                        });
                    });

                    hairline(ui, p);

                    section_heading(ui, "PARAMETERS", p);
                    ui.label(RichText::new("Agent name").size(12.0).color(p.ink_secondary));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.state.agent_name_input)
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Max steps").size(12.0).color(p.ink_secondary));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.state.max_steps)
                                    .range(1..=MAX_ALLOWED_STEPS)
                                    .speed(0.2),
                            );
                        });
                    });

                    ui.checkbox(&mut self.state.verbose, "Show step trace (verbose)");

                    hairline(ui, p);

                    section_heading(ui, "QUICK DIRECTIVES", p);
                    let disabled = self.state.is_running();
                    for (directive, desc) in [
                        ("/workspace", "List top-level entries"),
                        ("/read Cargo.toml", "Read Cargo.toml safely"),
                        ("/echo hello agent", "Test echo tool loop"),
                    ] {
                        let resp = ui.add_enabled(
                            !disabled,
                            egui::Button::new(RichText::new(directive).monospace().size(12.5))
                                .min_size(Vec2::new(ui.available_width(), 28.0)),
                        );
                        if resp.on_hover_text(desc).clicked() {
                            self.state
                                .submit_task(directive.to_string(), Some(ctx.clone()));
                        }
                    }

                    hairline(ui, p);

                    section_heading(
                        ui,
                        &format!("REGISTERED TOOLS ({})", self.state.tool_specs.len()),
                        p,
                    );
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
                                RichText::new(&spec.description)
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
        egui::Panel::bottom("task_composer")
            .frame(frame)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Task prompt / 任务输入")
                            .size(12.0)
                            .strong()
                            .color(p.ink_secondary),
                    );
                    if ui.available_width() >= 220.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("Enter run · F5 doctor · Ctrl+L clear")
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
                        .hint_text("输入 /workspace、/read README.md、/echo 你好 或任意任务...");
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
                        "Running..."
                    } else {
                        "Run"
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
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if let Some(notice) = self.state.banner_notice.clone() {
                egui::Frame::new()
                    .fill(p.error_bg)
                    .stroke(Stroke::new(1.0, p.error_border))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                            if ui.small_button("Dismiss").clicked() {
                                self.state.banner_notice = None;
                            }
                            ui.with_layout(
                                egui::Layout::top_down(egui::Align::LEFT),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(notice).size(12.5).color(p.error_ink),
                                        )
                                        .wrap(),
                                    );
                                },
                            );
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
                        render_entry(ui, entry, show_trace, last_copied, p, &mut copied_event);
                    }

                    if let Some((entry_id, text)) = copied_event {
                        ui.ctx().copy_text(text);
                        self.state.last_copied_entry_id = Some(entry_id);
                    }

                    if let Some(active_prompt) = self.state.in_flight_prompt() {
                        if !self.state.entries.is_empty() {
                            hairline(ui, p);
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("●").size(12.0).color(p.accent));
                            ui.label(
                                RichText::new(format!("Running task: {active_prompt}"))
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
        ui.add_space(28.0);
        ui.label(
            RichText::new("Working Agent Workbench")
                .size(24.0)
                .strong()
                .color(p.ink_primary),
        );
        ui.add_space(6.0);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Enter a task in the bottom bar or launch a starter directive below. Built-in tools run offline inside the selected workspace.",
                )
                .size(13.5)
                .color(p.ink_secondary),
            )
            .wrap(),
        );
        ui.add(
            egui::Label::new(
                RichText::new("在下方输入任务，或点击快捷入口运行内置离线工具循环。")
                    .size(13.0)
                    .color(p.ink_secondary),
            )
            .wrap(),
        );

        ui.add_space(18.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(RichText::new("Inspect Workspace (/workspace)").size(13.0))
                .clicked()
            {
                self.state
                    .submit_task("/workspace".to_string(), Some(ctx.clone()));
            }
            if ui
                .button(RichText::new("Read Cargo.toml (/read Cargo.toml)").size(13.0))
                .clicked()
            {
                self.state
                    .submit_task("/read Cargo.toml".to_string(), Some(ctx.clone()));
            }
            if ui
                .button(RichText::new("Run Doctor Check (F5)").size(13.0))
                .clicked()
            {
                self.state.run_doctor(Some(ctx.clone()));
            }
        });

        ui.add_space(22.0);
        hairline(ui, p);
        ui.label(
            RichText::new("STARTER DIRECTIVES")
                .size(11.0)
                .strong()
                .color(p.ink_secondary),
        );
        ui.add_space(6.0);
        for (cmd, detail) in [
            ("/workspace", "Inspect top-level files and directories in workspace_root"),
            ("/read <relative-path>", "Read a UTF-8 file strictly inside workspace_root (max 64 KiB)"),
            ("/echo <text>", "Echo text through the tool registry for pipeline checks"),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(cmd)
                        .monospace()
                        .strong()
                        .size(12.5)
                        .color(p.accent),
                );
                ui.label(RichText::new(detail).size(12.5).color(p.ink_secondary));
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
        let toggled = self.render_header(ui, initial_palette);
        if toggled {
            self.apply_theme(&ctx);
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
    p: Palette,
    copied_event: &mut Option<(usize, String)>,
) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        let copy_text = match &entry.outcome {
            EntryOutcome::Success { answer, .. } => answer.clone(),
            EntryOutcome::Error(err) => err.clone(),
        };
        let copy_label = if last_copied_entry_id == Some(entry.id) {
            "Copied"
        } else {
            "Copy"
        };
        if ui.small_button(copy_label).clicked() {
            *copied_event = Some((entry.id, copy_text));
        }

        match &entry.outcome {
            EntryOutcome::Success { steps, .. } => {
                let meta = if steps.is_empty() {
                    "OK".to_string()
                } else if steps.len() == 1 {
                    "1 step · OK".to_string()
                } else {
                    format!("{} steps · OK", steps.len())
                };
                ui.label(RichText::new(meta).size(12.0).color(p.ok_ink));
            }
            EntryOutcome::Error(_) => {
                ui.label(RichText::new("Error").size(12.0).strong().color(p.error_ink));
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

/// Launches the native desktop GUI window.
pub fn launch(config: AgentConfig, startup_notice: Option<String>) -> crate::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("leuild-Builder v{}", env!("CARGO_PKG_VERSION")))
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([780.0, 520.0]),
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        "leuild-Builder",
        options,
        Box::new(move |_cc| Ok(Box::new(DesktopApp::new(config, startup_notice)))),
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
        let mut state = GuiState::new(
            AgentConfig {
                workspace_root: PathBuf::from("nonexistent_dir_for_gui_test_999"),
                ..AgentConfig::default()
            },
            None,
        );
        assert_eq!(state.workspace_status(), WorkspaceStatus::Missing);

        state.run_doctor(None);
        wait_for_worker(&mut state);
        assert_eq!(state.entries.len(), 1);
        assert!(matches!(state.entries[0].outcome, EntryOutcome::Error(_)));

        state.submit_task("   ".to_string(), None);
        assert!(state.banner_notice.is_some());

        // Invalid config error surfaces as EntryOutcome::Error without spawning a worker.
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

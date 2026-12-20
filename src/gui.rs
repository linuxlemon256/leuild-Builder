use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

use crate::agent::{
    Agent, AgentEvent, ApprovalDecision, ApprovalRequest, RunHooks, SessionApprovals, StepRecord,
};
use crate::cli::{self, Command};
use crate::config::{
    AgentConfig, ApiProtocol, DEFAULT_SERVER_BIND, MAX_ALLOWED_STEPS, MAX_ALLOWED_TOKENS,
    MAX_TIMEOUT_SECS, PermissionMode,
};
use crate::error::AgentError;
use crate::llm::DynamicProvider;
use crate::provider::Message;
use crate::server::{ServerConfig, ServerHandle, start_server};
use crate::storage::{
    AppSettings, ChatSession, LocalStorage, SessionSummary, StoredTurn, TurnStatus,
    credential_scope_key, unix_now_secs,
};
use crate::tools::{ToolRegistry, ToolSafety, ToolSpec};

/// Tracks which startup fields were explicitly set by CLI arguments or environment
/// variables so they override persisted `settings.json` values cleanly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartupOverrides {
    pub agent_name: bool,
    pub workspace_root: bool,
    pub max_steps: bool,
    pub protocol: bool,
    pub api_base_url: bool,
    pub api_key: bool,
    pub model: bool,
    pub permission_mode: bool,
    pub timeout_secs: bool,
    pub max_tokens: bool,
    pub verbose: bool,
    pub language: bool,
}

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

    pub fn as_code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh",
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

/// Active tab inside the left workbench rail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SidebarTab {
    #[default]
    Chats,
    Settings,
}

fn protocol_label(protocol: ApiProtocol, lang: UiLanguage) -> &'static str {
    match protocol {
        ApiProtocol::LocalRule => lang.text("Local (Offline)", "本地规则（离线）"),
        ApiProtocol::OpenAiCompatible => lang.text("OpenAI Compatible", "OpenAI 兼容"),
        ApiProtocol::Gemini => lang.text("Gemini Native", "Gemini 原生"),
        ApiProtocol::Anthropic => lang.text("Anthropic Native", "Anthropic 原生"),
    }
}

fn permission_label(mode: PermissionMode, lang: UiLanguage) -> &'static str {
    match mode {
        PermissionMode::Ask => lang.text("Ask (confirm edits & shell)", "询问（写文件/命令需确认）"),
        PermissionMode::WorkspaceWrite => {
            lang.text("Workspace Write (ask shell)", "工作区可写（仅命令需确认）")
        }
        PermissionMode::ReadOnly => lang.text("Read-Only (safe inspect)", "只读模式（仅浏览搜索）"),
    }
}

fn permission_short_badge(mode: PermissionMode, lang: UiLanguage) -> &'static str {
    match mode {
        PermissionMode::Ask => lang.text("Ask", "询问"),
        PermissionMode::WorkspaceWrite => lang.text("Write", "可写"),
        PermissionMode::ReadOnly => lang.text("Read-Only", "只读"),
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
    Cancelled {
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

impl From<&TranscriptEntry> for StoredTurn {
    fn from(entry: &TranscriptEntry) -> Self {
        match &entry.outcome {
            EntryOutcome::Success { answer, steps } => Self {
                id: entry.id,
                prompt: entry.prompt.clone(),
                status: TurnStatus::Ok,
                answer: answer.clone(),
                steps: steps.clone(),
            },
            EntryOutcome::Cancelled { steps } => Self {
                id: entry.id,
                prompt: entry.prompt.clone(),
                status: TurnStatus::Cancelled,
                answer: String::new(),
                steps: steps.clone(),
            },
            EntryOutcome::Error(msg) => Self {
                id: entry.id,
                prompt: entry.prompt.clone(),
                status: TurnStatus::Error,
                answer: msg.clone(),
                steps: Vec::new(),
            },
        }
    }
}

impl From<StoredTurn> for TranscriptEntry {
    fn from(turn: StoredTurn) -> Self {
        let outcome = match turn.status {
            TurnStatus::Ok => EntryOutcome::Success {
                answer: turn.answer,
                steps: turn.steps,
            },
            TurnStatus::Cancelled => EntryOutcome::Cancelled { steps: turn.steps },
            TurnStatus::Error => EntryOutcome::Error(turn.answer),
        };
        Self {
            id: turn.id,
            prompt: turn.prompt,
            outcome,
        }
    }
}

enum WorkerMsg {
    Event(AgentEvent),
    ApprovalPrompt {
        request: ApprovalRequest,
        reply_tx: Sender<ApprovalDecision>,
    },
    Finished {
        outcome: EntryOutcome,
        updated_messages: Option<Vec<Message>>,
        updated_approvals: Option<SessionApprovals>,
    },
}

struct PendingApproval {
    request: ApprovalRequest,
    reply_tx: Sender<ApprovalDecision>,
    deny_note: String,
}

struct InFlightRun {
    prompt: String,
    cancel: Arc<AtomicBool>,
    rx: Receiver<WorkerMsg>,
    start_approval_gen: u64,
    current_step: usize,
    max_steps: usize,
    active_tool: Option<String>,
    live_notes: Vec<String>,
    live_steps: Vec<StepRecord>,
    pending_approval: Option<PendingApproval>,
    cancelling: bool,
}

/// Pure application state separated from `eframe` rendering for unit testing.
pub struct GuiState {
    pub workspace_input: String,
    pub agent_name_input: String,
    pub protocol: ApiProtocol,
    pub api_base_url_input: String,
    pub api_key_input: String,
    pub show_api_key: bool,
    pub remember_api_keys: bool,
    pub model_name: String,
    pub permission_mode: PermissionMode,
    pub timeout_secs: u64,
    pub max_tokens: u32,
    pub max_steps: usize,
    pub verbose: bool,
    pub dark_mode: bool,
    pub language: UiLanguage,
    pub sidebar_tab: SidebarTab,
    pub server_bind_input: String,
    pub server_token_input: String,
    pub show_server_token: bool,
    pub task_input: String,
    pub banner_notice: Option<String>,
    pub entries: Vec<TranscriptEntry>,
    pub tool_specs: Vec<ToolSpec>,
    pub session_list: Vec<SessionSummary>,
    pub active_session_id: String,
    pub active_session_title: String,
    pub session_approvals: SessionApprovals,
    approval_generation: u64,
    active_key_scope: String,
    conversation_messages: Vec<Message>,
    active_session_created: u64,
    per_protocol_models: BTreeMap<String, String>,
    per_protocol_base_urls: BTreeMap<String, String>,
    per_protocol_keys: BTreeMap<String, String>,
    storage: Option<LocalStorage>,
    next_entry_id: usize,
    in_flight: Option<InFlightRun>,
    server_handle: Option<ServerHandle>,
    needs_input_focus: bool,
    cached_ws_path: String,
    cached_ws_status: WorkspaceStatus,
    last_copied_token: Option<String>,
}

impl Drop for GuiState {
    fn drop(&mut self) {
        self.cancel_in_flight();
        self.stop_local_server();
        self.persist_settings();
    }
}

impl GuiState {
    /// Creates an isolated in-memory state (does not touch disk; ideal for tests).
    pub fn new(config: AgentConfig, startup_notice: Option<String>) -> Self {
        Self::with_language(config, startup_notice, UiLanguage::default())
    }

    /// Creates an isolated in-memory state with an explicit initial language.
    pub fn with_language(
        config: AgentConfig,
        startup_notice: Option<String>,
        language: UiLanguage,
    ) -> Self {
        Self::build_state(
            config,
            startup_notice,
            language,
            StartupOverrides::default(),
            None,
        )
    }

    /// Creates a state backed by persistent [`LocalStorage`], merging saved user settings,
    /// encrypted API keys, and previous chat sessions beneath explicit CLI/env `overrides`.
    pub fn with_storage(
        config: AgentConfig,
        startup_notice: Option<String>,
        language: UiLanguage,
        overrides: StartupOverrides,
        storage: LocalStorage,
    ) -> Self {
        Self::build_state(config, startup_notice, language, overrides, Some(storage))
    }

    fn build_state(
        mut config: AgentConfig,
        mut startup_notice: Option<String>,
        mut language: UiLanguage,
        overrides: StartupOverrides,
        storage: Option<LocalStorage>,
    ) -> Self {
        let mut dark_mode = false;
        let mut remember_api_keys = false;
        let mut per_protocol_models: BTreeMap<String, String> = BTreeMap::new();
        let mut per_protocol_base_urls: BTreeMap<String, String> = BTreeMap::new();
        let mut per_protocol_keys: BTreeMap<String, String> = BTreeMap::new();
        let mut server_bind_input = env::var("LEUILD_SERVER_BIND")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_SERVER_BIND.to_string());
        let env_bind_set = env::var("LEUILD_SERVER_BIND")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        let server_token_input = env::var("LEUILD_SERVER_TOKEN")
            .ok()
            .map(|v| v.trim().to_string())
            .unwrap_or_default();

        let mut loaded_session: Option<ChatSession> = None;
        let mut session_list = Vec::new();
        let mut notices = Vec::new();
        if let Some(n) = startup_notice.take() {
            notices.push(n);
        }

        if let Some(ref store) = storage {
            match store.load_settings() {
                Ok(Some(saved)) => {
                    if !overrides.agent_name && !saved.agent_name.trim().is_empty() {
                        config.agent_name = saved.agent_name;
                    }
                    if !overrides.workspace_root && !saved.workspace_root.trim().is_empty() {
                        config.workspace_root = PathBuf::from(saved.workspace_root);
                    }
                    if !overrides.protocol {
                        config.protocol = saved.protocol;
                    }
                    if !overrides.model && !saved.model.trim().is_empty() {
                        if !overrides.protocol {
                            config.model = saved.model;
                        } else if let Some(saved_m) =
                            saved.per_protocol_models.get(config.protocol.as_str())
                        {
                            config.model = saved_m.clone();
                        }
                    }
                    if !overrides.api_base_url {
                        if !overrides.protocol && !saved.api_base_url.trim().is_empty() {
                            config.api_base_url = Some(saved.api_base_url);
                        } else if let Some(saved_url) =
                            saved.per_protocol_base_urls.get(config.protocol.as_str())
                            && !saved_url.trim().is_empty()
                        {
                            config.api_base_url = Some(saved_url.clone());
                        }
                    }
                    if !overrides.permission_mode {
                        config.permission_mode = saved.permission_mode;
                    }
                    if !overrides.max_steps {
                        config.max_steps = saved.max_steps.clamp(1, MAX_ALLOWED_STEPS);
                    }
                    if !overrides.timeout_secs {
                        config.timeout_secs = saved.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
                    }
                    if !overrides.max_tokens {
                        config.max_tokens = saved.max_tokens.clamp(1, MAX_ALLOWED_TOKENS);
                    }
                    if !overrides.verbose {
                        config.verbose = saved.verbose;
                    }
                    if !overrides.language
                        && let Some(parsed_lang) = UiLanguage::parse(&saved.language)
                    {
                        language = parsed_lang;
                    }
                    dark_mode = saved.dark_mode;
                    remember_api_keys = saved.remember_api_keys;
                    per_protocol_models = saved.per_protocol_models;
                    per_protocol_base_urls = saved.per_protocol_base_urls;
                    if !env_bind_set && !saved.server_bind.trim().is_empty() {
                        server_bind_input = saved.server_bind;
                    }

                    if let Some(active_id) = saved.active_session_id {
                        if let Ok(Some(sess)) = store.load_session(&active_id) {
                            loaded_session = Some(sess);
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => notices.push(err.to_string()),
            }

            if remember_api_keys {
                match store.load_api_keys() {
                    Ok(keys) => per_protocol_keys = keys,
                    Err(err) => notices.push(err.to_string()),
                }
            }

            if let Ok(list) = store.list_sessions() {
                session_list = list;
            }
            if loaded_session.is_none()
                && let Some(first) = session_list.first()
                && let Ok(Some(sess)) = store.load_session(&first.id)
            {
                loaded_session = Some(sess);
            }
        }

        // Resolve active protocol+origin's API key: explicit CLI/env > saved encrypted key for exact origin > standard env var (only on default origin).
        let effective_base_str = config.api_base_url.as_deref().unwrap_or("");
        let initial_key_scope = credential_scope_key(config.protocol, effective_base_str);
        let is_default_origin = effective_base_str.trim().is_empty()
            || credential_scope_key(config.protocol, effective_base_str)
                == credential_scope_key(config.protocol, "");
        let mut api_key_input = config.api_key.clone().unwrap_or_default();
        if api_key_input.trim().is_empty() && config.protocol.is_remote() {
            if let Some(saved_k) = per_protocol_keys.get(&initial_key_scope) {
                api_key_input = saved_k.clone();
            } else if is_default_origin
                && let Some(legacy_k) = per_protocol_keys.get(config.protocol.as_str())
            {
                api_key_input = legacy_k.clone();
            } else if is_default_origin
                && let Some(std_env) = config.protocol.standard_key_env()
                && let Ok(val) = env::var(std_env)
                && !val.trim().is_empty()
            {
                api_key_input = val.trim().to_string();
            }
        }
        if !api_key_input.trim().is_empty() && config.protocol.is_remote() {
            per_protocol_keys.insert(initial_key_scope.clone(), api_key_input.clone());
        }

        let workspace_input = config.workspace_root.display().to_string();
        let initial_ws_status = WorkspaceStatus::check(&workspace_input);
        let registry = ToolRegistry::with_defaults();

        let active_session =
            loaded_session.unwrap_or_else(|| ChatSession::new(workspace_input.clone()));
        let entries: Vec<TranscriptEntry> = active_session
            .turns
            .into_iter()
            .map(TranscriptEntry::from)
            .collect();
        let next_entry_id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;

        let banner_notice = if notices.is_empty() {
            None
        } else {
            Some(notices.join(" "))
        };

        Self {
            cached_ws_path: workspace_input.clone(),
            cached_ws_status: initial_ws_status,
            workspace_input,
            agent_name_input: config.agent_name,
            protocol: config.protocol,
            api_base_url_input: config.api_base_url.unwrap_or_default(),
            api_key_input,
            show_api_key: false,
            remember_api_keys,
            model_name: config.model,
            permission_mode: config.permission_mode,
            timeout_secs: config.timeout_secs.clamp(1, MAX_TIMEOUT_SECS),
            max_tokens: config.max_tokens.clamp(1, MAX_ALLOWED_TOKENS),
            max_steps: config.max_steps.clamp(1, MAX_ALLOWED_STEPS),
            verbose: config.verbose,
            dark_mode,
            language,
            sidebar_tab: SidebarTab::Chats,
            server_bind_input,
            server_token_input,
            show_server_token: false,
            task_input: String::new(),
            banner_notice,
            entries,
            tool_specs: registry.specs(),
            session_list,
            active_session_id: active_session.id,
            active_session_title: active_session.title,
            session_approvals: SessionApprovals::default(),
            approval_generation: 0,
            active_key_scope: initial_key_scope,
            conversation_messages: active_session.messages,
            active_session_created: active_session.created_unix_secs,
            per_protocol_models,
            per_protocol_base_urls,
            per_protocol_keys,
            storage,
            next_entry_id,
            in_flight: None,
            server_handle: None,
            needs_input_focus: true,
            last_copied_token: None,
        }
    }

    pub fn toggle_language(&mut self) {
        self.language = self.language.toggle();
        self.persist_settings();
    }

    pub fn toggle_theme(&mut self) {
        self.dark_mode = !self.dark_mode;
        self.persist_settings();
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        if self.permission_mode != mode {
            self.permission_mode = mode;
            self.persist_settings();
        }
    }

    pub fn reset_session_approvals(&mut self) {
        self.session_approvals = SessionApprovals::default();
        self.approval_generation = self.approval_generation.wrapping_add(1);
    }

    /// Switches active API protocol, saving the outgoing `(protocol, origin)`'s key
    /// and restoring any remembered model/URL/key for the incoming protocol & origin.
    pub fn set_protocol(&mut self, next: ApiProtocol) {
        if self.protocol == next {
            return;
        }
        let prev_key = self.protocol.as_str().to_string();
        let prev_default_model = self.protocol.default_model();
        if !self.model_name.trim().is_empty() && self.model_name.trim() != prev_default_model {
            self.per_protocol_models
                .insert(prev_key.clone(), self.model_name.trim().to_string());
        }
        if !self.api_base_url_input.trim().is_empty() {
            self.per_protocol_base_urls
                .insert(prev_key.clone(), self.api_base_url_input.trim().to_string());
        } else {
            self.per_protocol_base_urls.remove(&prev_key);
        }
        self.sync_current_key_to_map();

        self.protocol = next;
        let next_key = next.as_str();
        self.model_name = self
            .per_protocol_models
            .get(next_key)
            .cloned()
            .unwrap_or_else(|| next.default_model().to_string());
        self.api_base_url_input = self
            .per_protocol_base_urls
            .get(next_key)
            .cloned()
            .unwrap_or_default();

        self.load_key_for_current_scope();
        self.persist_settings();
    }

    /// Detects base-URL origin changes and swaps to the key bound to the new origin
    /// so an existing API key is never accidentally sent to a different host.
    pub fn handle_base_url_changed(&mut self) {
        let new_scope = credential_scope_key(self.protocol, &self.api_base_url_input);
        if new_scope != self.active_key_scope {
            self.sync_current_key_to_map();
            self.active_key_scope = new_scope;
            self.load_key_for_current_scope();
        }
        self.persist_settings();
    }

    fn load_key_for_current_scope(&mut self) {
        let scope = credential_scope_key(self.protocol, &self.api_base_url_input);
        self.active_key_scope = scope.clone();
        if !self.protocol.is_remote() {
            self.api_key_input.clear();
            return;
        }
        let is_default_origin = scope == credential_scope_key(self.protocol, "");
        self.api_key_input = self
            .per_protocol_keys
            .get(&scope)
            .cloned()
            .or_else(|| {
                if is_default_origin {
                    self.protocol
                        .standard_key_env()
                        .and_then(|k| env::var(k).ok())
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                } else {
                    None
                }
            })
            .unwrap_or_default();
    }

    pub fn set_remember_api_keys(&mut self, remember: bool) {
        self.remember_api_keys = remember;
        if remember {
            self.sync_current_key_to_map();
            if let Some(ref store) = self.storage
                && let Err(err) = store.save_api_keys(&self.per_protocol_keys)
            {
                self.banner_notice = Some(err.to_string());
            }
        } else if let Some(ref store) = self.storage
            && let Err(err) = store.clear_api_keys()
        {
            self.banner_notice = Some(err.to_string());
        }
        self.persist_settings();
    }

    pub fn save_current_api_key_if_remembered(&mut self) {
        self.sync_current_key_to_map();
        if self.remember_api_keys
            && let Some(ref store) = self.storage
            && let Err(err) = store.save_api_keys(&self.per_protocol_keys)
        {
            self.banner_notice = Some(err.to_string());
        }
    }

    pub fn clear_saved_api_keys(&mut self) {
        self.per_protocol_keys.clear();
        self.api_key_input.clear();
        self.remember_api_keys = false;
        if let Some(ref store) = self.storage
            && let Err(err) = store.clear_api_keys()
        {
            self.banner_notice = Some(err.to_string());
        }
        self.persist_settings();
    }

    fn sync_current_key_to_map(&mut self) {
        if self.protocol.is_remote() {
            let scope = self.active_key_scope.clone();
            let trimmed = self.api_key_input.trim();
            if trimmed.is_empty() {
                self.per_protocol_keys.remove(&scope);
            } else {
                self.per_protocol_keys.insert(scope, trimmed.to_string());
            }
        }
    }

    /// Starts a fresh empty chat session (persisting any existing non-empty session first).
    pub fn start_new_session(&mut self) {
        if self.is_running() {
            return;
        }
        if !self.entries.is_empty() {
            self.persist_active_session();
        }
        let fresh = ChatSession::new(self.workspace_input.trim());
        self.active_session_id = fresh.id;
        self.active_session_title = fresh.title;
        self.active_session_created = fresh.created_unix_secs;
        self.conversation_messages.clear();
        self.entries.clear();
        self.next_entry_id = 1;
        self.reset_session_approvals();
        self.banner_notice = None;
        self.last_copied_token = None;
        self.needs_input_focus = true;
        self.persist_settings();
    }

    /// Switches to a persisted chat session by ID.
    pub fn load_session_by_id(&mut self, id: &str) {
        if self.is_running() || self.active_session_id == id {
            return;
        }
        let Some(store) = self.storage.clone() else {
            return;
        };
        if !self.entries.is_empty() {
            self.persist_active_session();
        }
        match store.load_session(id) {
            Ok(Some(sess)) => {
                self.active_session_id = sess.id;
                self.active_session_title = sess.title;
                self.active_session_created = sess.created_unix_secs;
                self.conversation_messages = sess.messages;
                self.entries = sess.turns.into_iter().map(TranscriptEntry::from).collect();
                self.next_entry_id = self.entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
                self.reset_session_approvals();
                self.banner_notice = None;
                self.last_copied_token = None;
                if !sess.workspace_root.trim().is_empty()
                    && Path::new(sess.workspace_root.trim()).is_dir()
                {
                    self.workspace_input = sess.workspace_root;
                    self.refresh_workspace_status();
                }
                self.persist_settings();
            }
            Ok(None) => {
                self.refresh_session_list();
            }
            Err(err) => {
                self.banner_notice = Some(err.to_string());
            }
        }
    }

    /// Deletes a saved chat session from disk (starting a fresh chat if it was active).
    pub fn delete_session_by_id(&mut self, id: &str) {
        if self.is_running() {
            return;
        }
        let deleting_active = self.active_session_id == id;
        if let Some(ref store) = self.storage
            && let Err(err) = store.delete_session(id)
        {
            self.banner_notice = Some(err.to_string());
            return;
        }
        self.refresh_session_list();
        if deleting_active {
            if let Some(first_id) = self.session_list.first().map(|s| s.id.clone()) {
                self.active_session_id.clear();
                self.load_session_by_id(&first_id);
            } else {
                self.entries.clear();
                self.conversation_messages.clear();
                self.start_new_session();
            }
        }
    }

    pub fn persist_settings(&mut self) {
        if !self.model_name.trim().is_empty()
            && self.model_name.trim() != self.protocol.default_model()
        {
            self.per_protocol_models
                .insert(self.protocol.as_str().to_string(), self.model_name.trim().to_string());
        }
        if !self.api_base_url_input.trim().is_empty() {
            self.per_protocol_base_urls.insert(
                self.protocol.as_str().to_string(),
                self.api_base_url_input.trim().to_string(),
            );
        }
        let Some(store) = self.storage.clone() else {
            return;
        };
        let settings = AppSettings {
            agent_name: self.agent_name_input.trim().to_string(),
            workspace_root: self.workspace_input.trim().to_string(),
            protocol: self.protocol,
            model: self.model_name.trim().to_string(),
            api_base_url: self.api_base_url_input.trim().to_string(),
            per_protocol_models: self.per_protocol_models.clone(),
            per_protocol_base_urls: self.per_protocol_base_urls.clone(),
            permission_mode: self.permission_mode,
            max_steps: self.max_steps,
            timeout_secs: self.timeout_secs,
            max_tokens: self.max_tokens,
            verbose: self.verbose,
            dark_mode: self.dark_mode,
            language: self.language.as_code().to_string(),
            remember_api_keys: self.remember_api_keys,
            server_bind: self.server_bind_input.trim().to_string(),
            active_session_id: (!self.entries.is_empty()).then(|| self.active_session_id.clone()),
        };
        let _ = store.save_settings(&settings);
    }

    fn persist_active_session(&mut self) {
        let Some(store) = self.storage.clone() else {
            return;
        };
        let now = unix_now_secs();
        let session = ChatSession {
            id: self.active_session_id.clone(),
            title: self.active_session_title.clone(),
            created_unix_secs: self.active_session_created,
            updated_unix_secs: now,
            workspace_root: self.workspace_input.trim().to_string(),
            messages: self.conversation_messages.clone(),
            turns: self.entries.iter().map(StoredTurn::from).collect(),
        };
        if let Err(err) = store.save_session(&session) {
            self.banner_notice = Some(err.to_string());
        } else {
            self.refresh_session_list();
            self.persist_settings();
        }
    }

    fn refresh_session_list(&mut self) {
        if let Some(ref store) = self.storage
            && let Ok(list) = store.list_sessions()
        {
            self.session_list = list;
        }
    }

    pub fn is_running(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn has_pending_approval(&self) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|run| run.pending_approval.is_some())
    }

    pub fn pending_approval_request(&self) -> Option<&ApprovalRequest> {
        self.in_flight
            .as_ref()
            .and_then(|run| run.pending_approval.as_ref())
            .map(|p| &p.request)
    }

    pub fn in_flight_prompt(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|run| run.prompt.as_str())
    }

    /// Resolves the active approval prompt and resumes the background worker immediately.
    pub fn respond_approval(&mut self, decision: ApprovalDecision) {
        if let Some(run) = self.in_flight.as_mut()
            && let Some(pending) = run.pending_approval.take()
        {
            let _ = pending.reply_tx.send(decision);
        }
    }

    /// Signals cancellation to the running agent turn (and unblocks any pending approval).
    pub fn cancel_in_flight(&mut self) {
        if let Some(run) = self.in_flight.as_mut() {
            run.cancelling = true;
            run.cancel.store(true, Ordering::Release);
            if let Some(pending) = run.pending_approval.take() {
                let _ = pending
                    .reply_tx
                    .send(ApprovalDecision::Deny(Some("cancelled by user".to_string())));
            }
        }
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
                self.persist_settings();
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

    pub fn workspace_status(&mut self) -> WorkspaceStatus {
        if self.workspace_input != self.cached_ws_path {
            self.reset_session_approvals();
            self.refresh_workspace_status();
        }
        self.cached_ws_status
    }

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
            permission_mode: self.permission_mode,
            verbose: self.verbose,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn clear_history(&mut self) {
        if self.is_running() {
            return;
        }
        self.entries.clear();
        self.conversation_messages.clear();
        self.active_session_title.clear();
        self.reset_session_approvals();
        self.banner_notice = None;
        self.last_copied_token = None;
        if let Some(ref store) = self.storage {
            let _ = store.delete_session(&self.active_session_id);
        }
        self.refresh_session_list();
        self.persist_settings();
    }

    pub fn reset_workspace_to_cwd(&mut self) {
        if let Ok(cwd) = env::current_dir() {
            let next = cwd.display().to_string();
            if next != self.workspace_input {
                self.workspace_input = next;
                self.reset_session_approvals();
                self.refresh_workspace_status();
                self.persist_settings();
            }
        }
    }

    /// Runs the built-in `doctor` diagnostic on a background worker thread.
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

        self.spawn_worker("doctor".to_string(), 1, repaint_ctx, move |tx, _cancel, ctx| {
            let mut buf = Vec::new();
            let outcome = match cli::dispatch(Command::Doctor, config, &mut buf) {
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
            };
            let _ = tx.send(WorkerMsg::Finished {
                outcome,
                updated_messages: None,
                updated_approvals: None,
            });
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    /// Submits a conversational turn on a background thread using the active session
    /// history, permission mode, live event streaming, and interactive approval channel.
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
        self.save_current_api_key_if_remembered();
        self.persist_settings();

        let config = match self.build_config() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.push_entry(trimmed, EntryOutcome::Error(err.to_string()));
                return;
            }
        };

        if self.active_session_title.trim().is_empty() {
            let mut tmp = ChatSession::new("");
            tmp.ensure_title_from_prompt(&trimmed);
            self.active_session_title = tmp.title;
        }

        let worker_prompt = trimmed.clone();
        let mut history_snapshot = self.conversation_messages.clone();
        let mut approvals_snapshot = self.session_approvals;
        let max_steps = config.max_steps;

        self.spawn_worker(trimmed, max_steps, repaint_ctx, move |tx, cancel, ctx| {
            let tx_events = tx.clone();
            let ctx_events = ctx.clone();
            let mut on_event = move |ev: AgentEvent| {
                let _ = tx_events.send(WorkerMsg::Event(ev));
                if let Some(ref c) = ctx_events {
                    c.request_repaint();
                }
            };

            let tx_approve = tx.clone();
            let ctx_approve = ctx.clone();
            let cancel_approve = Arc::clone(&cancel);
            let mut on_approval = move |request: ApprovalRequest| -> ApprovalDecision {
                if cancel_approve.load(Ordering::Acquire) {
                    return ApprovalDecision::Deny(Some("cancelled by user".to_string()));
                }
                let (reply_tx, reply_rx) = mpsc::channel();
                if tx_approve
                    .send(WorkerMsg::ApprovalPrompt { request, reply_tx })
                    .is_err()
                {
                    return ApprovalDecision::Deny(Some("UI channel closed".to_string()));
                }
                if let Some(ref c) = ctx_approve {
                    c.request_repaint();
                }
                loop {
                    if cancel_approve.load(Ordering::Acquire) {
                        return ApprovalDecision::Deny(Some("cancelled by user".to_string()));
                    }
                    match reply_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(decision) => return decision,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => {
                            return ApprovalDecision::Deny(Some("approval cancelled".to_string()));
                        }
                    }
                }
            };

            let result = DynamicProvider::from_config(&config)
                .and_then(|provider| Agent::new(config, provider, ToolRegistry::with_defaults()))
                .and_then(|agent| {
                    let mut hooks = RunHooks {
                        cancel: Some(Arc::clone(&cancel)),
                        on_event: Some(&mut on_event),
                        on_approval: Some(&mut on_approval),
                    };
                    agent.run_conversation(
                        &mut history_snapshot,
                        &worker_prompt,
                        &mut approvals_snapshot,
                        &mut hooks,
                    )
                });

            let (outcome, updated_messages, updated_approvals) = match result {
                Ok(report) => (
                    EntryOutcome::Success {
                        answer: report.final_answer,
                        steps: report.steps,
                    },
                    Some(history_snapshot),
                    Some(approvals_snapshot),
                ),
                Err(AgentError::Cancelled) => (
                    EntryOutcome::Cancelled { steps: Vec::new() },
                    Some(history_snapshot),
                    Some(approvals_snapshot),
                ),
                Err(err) => (
                    EntryOutcome::Error(err.to_string()),
                    Some(history_snapshot),
                    Some(approvals_snapshot),
                ),
            };

            let _ = tx.send(WorkerMsg::Finished {
                outcome,
                updated_messages,
                updated_approvals,
            });
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    fn spawn_worker<F>(
        &mut self,
        prompt: String,
        max_steps: usize,
        repaint_ctx: Option<egui::Context>,
        job: F,
    ) where
        F: FnOnce(Sender<WorkerMsg>, Arc<AtomicBool>, Option<egui::Context>) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);

        let spawned = thread::Builder::new()
            .name("leuild-agent-worker".to_string())
            .spawn(move || {
                job(tx, worker_cancel, repaint_ctx);
            });

        match spawned {
            Ok(_) => {
                self.in_flight = Some(InFlightRun {
                    prompt,
                    cancel,
                    rx,
                    start_approval_gen: self.approval_generation,
                    current_step: 0,
                    max_steps,
                    active_tool: None,
                    live_notes: Vec::new(),
                    live_steps: Vec::new(),
                    pending_approval: None,
                    cancelling: false,
                });
            }
            Err(err) => {
                self.push_entry(
                    prompt,
                    EntryOutcome::Error(format!("failed to spawn agent worker thread: {err}")),
                );
            }
        }
    }

    /// Drains all live progress events and approval requests from the worker thread.
    /// Returns `true` when the active run completes.
    pub fn poll_worker(&mut self) -> bool {
        let mut finished_payload: Option<(
            EntryOutcome,
            Option<Vec<Message>>,
            Option<SessionApprovals>,
        )> = None;
        let mut disconnected = false;

        if let Some(run) = self.in_flight.as_mut() {
            loop {
                match run.rx.try_recv() {
                    Ok(WorkerMsg::Event(ev)) => match ev {
                        AgentEvent::StepStarted { step, max_steps } => {
                            run.current_step = step;
                            run.max_steps = max_steps;
                            run.active_tool = None;
                        }
                        AgentEvent::AssistantNote(note) => {
                            run.live_notes.push(note);
                        }
                        AgentEvent::ToolStarted { summary, .. } => {
                            run.active_tool = Some(summary);
                        }
                        AgentEvent::ToolFinished {
                            step,
                            tool_name,
                            summary,
                            ok,
                            output,
                        } => {
                            run.active_tool = None;
                            run.live_steps.push(StepRecord {
                                step,
                                action: format!("call_tool:{tool_name}"),
                                summary: Some(summary),
                                observation: Some(output),
                                is_error: !ok,
                            });
                        }
                    },
                    Ok(WorkerMsg::ApprovalPrompt { request, reply_tx }) => {
                        if run.cancelling || run.cancel.load(Ordering::Acquire) {
                            let _ = reply_tx
                                .send(ApprovalDecision::Deny(Some("cancelled by user".to_string())));
                        } else {
                            run.pending_approval = Some(PendingApproval {
                                request,
                                reply_tx,
                                deny_note: String::new(),
                            });
                        }
                    }
                    Ok(WorkerMsg::Finished {
                        outcome,
                        updated_messages,
                        updated_approvals,
                    }) => {
                        finished_payload = Some((outcome, updated_messages, updated_approvals));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if let Some((mut outcome, updated_messages, updated_approvals)) = finished_payload {
            let run = self.in_flight.take().expect("in_flight must exist");
            if let EntryOutcome::Cancelled { ref mut steps } = outcome {
                *steps = run.live_steps;
            }
            if let Some(msgs) = updated_messages {
                self.conversation_messages = msgs;
            }
            if let Some(approvals) = updated_approvals
                && run.start_approval_gen == self.approval_generation
            {
                self.session_approvals = approvals;
            }
            self.push_entry(run.prompt, outcome);
            self.persist_active_session();
            return true;
        }

        if disconnected {
            let prompt = self
                .in_flight
                .take()
                .map(|r| r.prompt)
                .unwrap_or_default();
            self.push_entry(
                prompt,
                EntryOutcome::Error("background agent worker exited unexpectedly".to_string()),
            );
            self.persist_active_session();
            return true;
        }

        false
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
        "workspace_info" => "巡检工作区顶层文件与目录",
        "list_dir" => "递归列出工作区目录树（默认跳过 .git、target 等目录）",
        "search_files" => "在工作区源码中全文搜索关键词并返回文件路径与行号",
        "read_file" => "安全读取工作区内 UTF-8 文本文件，支持按起止行号分片读取",
        "write_file" => "在工作区内创建或覆盖 UTF-8 文本文件（含 Diff 预览）",
        "edit_file" => "精确替换工作区文件内容并返回统一 Diff",
        "run_command" => "在工作区目录内执行 Shell 命令（带超时、输出上限与可中断）",
        _ => &spec.description,
    }
}

fn safety_tag(safety: ToolSafety, lang: UiLanguage) -> &'static str {
    match safety {
        ToolSafety::ReadOnly => lang.text("read", "只读"),
        ToolSafety::WorkspaceWrite => lang.text("write", "写入"),
        ToolSafety::CommandExecution => lang.text("shell", "命令"),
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
    warn_bg: Color32,
    warn_border: Color32,
    warn_ink: Color32,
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
                warn_bg: Color32::from_rgb(0x26, 0x1F, 0x13),
                warn_border: Color32::from_rgb(0xD9, 0x77, 0x06),
                warn_ink: Color32::from_rgb(0xFB, 0xBF, 0x24),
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
                warn_bg: Color32::from_rgb(0xFD, 0xF8, 0xEC),
                warn_border: Color32::from_rgb(0xB4, 0x53, 0x09),
                warn_ink: Color32::from_rgb(0x92, 0x40, 0x0E),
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
    fn new(
        config: AgentConfig,
        startup_notice: Option<String>,
        language: UiLanguage,
        overrides: StartupOverrides,
    ) -> Self {
        Self {
            state: GuiState::with_storage(
                config,
                startup_notice,
                language,
                overrides,
                LocalStorage::default_user_dir(),
            ),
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
        let new_chat_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::N);
        let doctor_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::F5);
        let (clear_pressed, new_chat_pressed, doctor_pressed) = ctx.input_mut(|input| {
            let clear = input.consume_shortcut(&clear_shortcut);
            let new_chat = input.consume_shortcut(&new_chat_shortcut);
            let doctor = input.consume_shortcut(&doctor_shortcut);
            (clear, new_chat, doctor)
        });

        if new_chat_pressed && !self.state.is_running() {
            self.state.start_new_session();
        }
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
                        self.state.toggle_theme();
                        theme_toggled = true;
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

                    if ui
                        .add_enabled(
                            !self.state.is_running(),
                            egui::Button::new(lang.text("+ New", "+ 新对话")),
                        )
                        .on_hover_text(lang.text(
                            "Start a fresh conversation (Ctrl+N)",
                            "开启新的多轮对话 (Ctrl+N)",
                        ))
                        .clicked()
                    {
                        self.state.start_new_session();
                    }

                    let (status_text, status_color) = if let Some(ref run) = self.state.in_flight {
                        if run.cancelling {
                            (lang.text("Stopping...", "正在停止...").to_string(), p.error_ink)
                        } else if run.pending_approval.is_some() {
                            (
                                lang.text("Waiting approval", "等待确认").to_string(),
                                p.warn_ink,
                            )
                        } else if run.current_step > 0 {
                            (
                                match lang {
                                    UiLanguage::En => {
                                        format!("Step {}/{}", run.current_step, run.max_steps)
                                    }
                                    UiLanguage::Zh => {
                                        format!("第 {}/{} 步", run.current_step, run.max_steps)
                                    }
                                },
                                p.accent,
                            )
                        } else {
                            (lang.text("Running...", "运行中...").to_string(), p.accent)
                        }
                    } else {
                        (lang.text("Ready", "就绪").to_string(), p.ok_ink)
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
                // Clean 2-tab rail switch keeping the exact sharp 2px radius and palette.
                let half_w = ((ui.available_width() - 6.0) * 0.5).max(80.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for (tab, label_en, label_zh) in [
                        (SidebarTab::Chats, "Chats", "会话"),
                        (SidebarTab::Settings, "Settings", "配置"),
                    ] {
                        let active = self.state.sidebar_tab == tab;
                        let (fg, fill, stroke) = if active {
                            (p.accent_ink, p.accent, p.accent_hover)
                        } else {
                            (p.ink_primary, p.chrome_bg, p.border)
                        };
                        let btn = egui::Button::new(
                            RichText::new(lang.text(label_en, label_zh))
                                .size(12.5)
                                .strong()
                                .color(fg),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(1.0, stroke))
                        .corner_radius(CornerRadius::same(2))
                        .min_size(Vec2::new(half_w, 28.0));
                        if ui.add(btn).clicked() {
                            self.state.sidebar_tab = tab;
                        }
                    }
                });

                hairline(ui, p);

                egui::ScrollArea::vertical().show(ui, |ui| match self.state.sidebar_tab {
                    SidebarTab::Chats => self.render_chats_tab(ui, p, ctx.clone()),
                    SidebarTab::Settings => self.render_settings_tab(ui, p),
                });
            });
    }

    fn render_chats_tab(&mut self, ui: &mut egui::Ui, p: Palette, ctx: egui::Context) {
        let lang = self.state.language;
        let disabled = self.state.is_running();

        if ui
            .add_enabled(
                !disabled,
                egui::Button::new(
                    RichText::new(lang.text("+ New Chat", "+ 新建对话"))
                        .size(12.5)
                        .strong(),
                )
                .min_size(Vec2::new(ui.available_width(), 28.0)),
            )
            .clicked()
        {
            self.state.start_new_session();
        }

        hairline(ui, p);

        section_heading(ui, lang.text("WORKSPACE", "工作区"), p);
        let ws_resp = ui.add_enabled(
            !disabled,
            egui::TextEdit::singleline(&mut self.state.workspace_input)
                .desired_width(f32::INFINITY)
                .hint_text(lang.text("Workspace directory path", "工作区目录路径")),
        );
        if ws_resp.lost_focus() {
            self.state.persist_settings();
        }

        let ws_status = self.state.workspace_status();
        let status_color = match ws_status {
            WorkspaceStatus::Ready => p.ok_ink,
            _ => p.error_ink,
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("● {}", ws_status.label(lang)))
                    .size(11.5)
                    .color(status_color),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !disabled,
                        egui::Button::new(lang.text("Use CWD", "当前目录")).small(),
                    )
                    .clicked()
                {
                    self.state.reset_workspace_to_cwd();
                }
            });
        });

        ui.add_space(4.0);
        let mut mode_choice = self.state.permission_mode;
        egui::ComboBox::from_id_salt("chats_permission_mode")
            .width(ui.available_width())
            .selected_text(permission_label(mode_choice, lang))
            .show_ui(ui, |ui| {
                for m in PermissionMode::ALL {
                    ui.selectable_value(&mut mode_choice, m, permission_label(m, lang));
                }
            });
        if mode_choice != self.state.permission_mode {
            self.state.set_permission_mode(mode_choice);
        }

        if self.state.protocol == ApiProtocol::LocalRule {
            ui.add_space(4.0);
            if ui
                .small_button(lang.text("Configure LLM API ->", "配置大模型接口 ->"))
                .clicked()
            {
                self.state.sidebar_tab = SidebarTab::Settings;
            }
        }

        hairline(ui, p);

        let sessions_title = match lang {
            UiLanguage::En => format!("SESSIONS ({})", self.state.session_list.len()),
            UiLanguage::Zh => format!("历史会话 ({})", self.state.session_list.len()),
        };
        section_heading(ui, &sessions_title, p);

        if self.state.session_list.is_empty() {
            ui.label(
                RichText::new(lang.text(
                    "No saved chats yet. Send a message to start.",
                    "暂无历史会话，发一条消息即自动保存。",
                ))
                .size(11.5)
                .color(p.ink_secondary),
            );
        } else {
            let mut switch_to: Option<String> = None;
            let mut delete_id: Option<String> = None;

            for sess in &self.state.session_list {
                let is_active = sess.id == self.state.active_session_id;
                let title = if sess.title.trim().is_empty() {
                    lang.text("Untitled Chat", "未命名会话")
                } else {
                    sess.title.as_str()
                };
                let row_fill = if is_active { p.code_bg } else { p.chrome_bg };
                let row_stroke = if is_active { p.accent } else { p.border };

                egui::Frame::new()
                    .fill(row_fill)
                    .stroke(Stroke::new(1.0, row_stroke))
                    .corner_radius(CornerRadius::same(2))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 22.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_enabled(!disabled, egui::Button::new("×").small())
                                    .on_hover_text(lang.text("Delete session", "删除会话"))
                                    .clicked()
                                {
                                    delete_id = Some(sess.id.clone());
                                }
                                let turns_badge = match lang {
                                    UiLanguage::En => format!("{}t", sess.turn_count),
                                    UiLanguage::Zh => format!("{}轮", sess.turn_count),
                                };
                                ui.label(
                                    RichText::new(turns_badge)
                                        .monospace()
                                        .size(10.5)
                                        .color(p.ink_secondary),
                                );
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let label_resp = ui.add(
                                            egui::Label::new(
                                                RichText::new(title)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(if is_active {
                                                        p.accent
                                                    } else {
                                                        p.ink_primary
                                                    }),
                                            )
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                        );
                                        if !disabled && label_resp.clicked() {
                                            switch_to = Some(sess.id.clone());
                                        }
                                    },
                                );
                            },
                        );
                    });
                ui.add_space(4.0);
            }

            if let Some(id) = delete_id {
                self.state.delete_session_by_id(&id);
            } else if let Some(id) = switch_to {
                self.state.load_session_by_id(&id);
            }
        }

        hairline(ui, p);

        section_heading(ui, lang.text("QUICK DIRECTIVES", "快捷指令"), p);
        for (directive, desc_en, desc_zh) in [
            ("/workspace", "List top-level entries", "列出工作区顶层条目"),
            ("/ls", "List workspace directory tree", "递归查看工作区目录树"),
            ("/read Cargo.toml", "Read Cargo.toml safely", "安全读取 Cargo.toml"),
            ("/echo hello agent", "Test echo tool loop", "测试 echo 工具调用链路"),
        ] {
            let resp = ui.add_enabled(
                !disabled,
                egui::Button::new(RichText::new(directive).monospace().size(12.0))
                    .min_size(Vec2::new(ui.available_width(), 26.0)),
            );
            if resp.on_hover_text(lang.text(desc_en, desc_zh)).clicked() {
                self.state
                    .submit_task(directive.to_string(), Some(ctx.clone()));
            }
        }
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui, p: Palette) {
        let lang = self.state.language;

        section_heading(ui, lang.text("PERMISSION MODE", "权限与安全策略"), p);
        let mut mode_choice = self.state.permission_mode;
        egui::ComboBox::from_id_salt("settings_permission_mode")
            .width(ui.available_width())
            .selected_text(permission_label(mode_choice, lang))
            .show_ui(ui, |ui| {
                for m in PermissionMode::ALL {
                    ui.selectable_value(&mut mode_choice, m, permission_label(m, lang));
                }
            });
        if mode_choice != self.state.permission_mode {
            self.state.set_permission_mode(mode_choice);
        }

        if self.state.session_approvals.allow_workspace_writes
            || self.state.session_approvals.allow_commands
        {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(lang.text("Session grants active", "当前会话已有放行授权"))
                        .size(11.5)
                        .color(p.warn_ink),
                );
                if ui
                    .small_button(lang.text("Reset", "撤销"))
                    .clicked()
                {
                    self.state.reset_session_approvals();
                }
            });
        }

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
        let model_resp = ui.add(
            egui::TextEdit::singleline(&mut self.state.model_name)
                .desired_width(f32::INFINITY)
                .hint_text(self.state.protocol.default_model()),
        );
        if model_resp.lost_focus() {
            self.state.persist_settings();
        }

        if self.state.protocol.is_remote() {
            ui.add_space(4.0);
            ui.label(
                RichText::new(lang.text("Base URL (optional)", "接口地址（可选）"))
                    .size(12.0)
                    .color(p.ink_secondary),
            );
            let url_resp = ui.add(
                egui::TextEdit::singleline(&mut self.state.api_base_url_input)
                    .desired_width(f32::INFINITY)
                    .hint_text(self.state.protocol.default_base_url()),
            );
            if url_resp.lost_focus() {
                self.state.handle_base_url_changed();
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(lang.text("API Key", "API 密钥"))
                        .size(12.0)
                        .color(p.ink_secondary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let toggle_txt = if self.state.show_api_key {
                        lang.text("Hide", "隐藏")
                    } else {
                        lang.text("Show", "显示")
                    };
                    if ui.small_button(toggle_txt).clicked() {
                        self.state.show_api_key = !self.state.show_api_key;
                    }
                });
            });
            let key_resp = ui.add(
                egui::TextEdit::singleline(&mut self.state.api_key_input)
                    .password(!self.state.show_api_key)
                    .desired_width(f32::INFINITY)
                    .hint_text(lang.text(
                        "Env var or enter here",
                        "优先读环境变量，或在此填入",
                    )),
            );
            if key_resp.lost_focus() {
                self.state.save_current_api_key_if_remembered();
            }

            ui.add_space(2.0);
            let mut remember = self.state.remember_api_keys;
            if ui
                .checkbox(
                    &mut remember,
                    lang.text(
                        "Remember key locally (OS-encrypted)",
                        "记住密钥（本机用户级加密保存）",
                    ),
                )
                .changed()
            {
                self.state.set_remember_api_keys(remember);
            }
            if self.state.remember_api_keys {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(lang.text("Saved in user profile", "保存在系统用户目录"))
                            .size(11.0)
                            .color(p.ok_ink),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(lang.text("Clear saved", "清除密钥"))
                            .clicked()
                        {
                            self.state.clear_saved_api_keys();
                        }
                    });
                });
            }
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
                .hint_text(lang.text("Empty = loopback read-only", "留空仅本机只读访问")),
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
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.state.agent_name_input)
                    .desired_width(f32::INFINITY),
            )
            .lost_focus()
        {
            self.state.persist_settings();
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(lang.text("Max steps", "最大步数"))
                    .size(12.0)
                    .color(p.ink_secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.max_steps)
                            .range(1..=MAX_ALLOWED_STEPS)
                            .speed(0.2),
                    )
                    .changed()
                {
                    self.state.persist_settings();
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(lang.text("Timeout (s)", "超时（秒）"))
                    .size(12.0)
                    .color(p.ink_secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.timeout_secs)
                            .range(1..=MAX_TIMEOUT_SECS)
                            .speed(1.0),
                    )
                    .changed()
                {
                    self.state.persist_settings();
                }
            });
        });

        ui.horizontal(|ui| {
            ui.label(
                RichText::new(lang.text("Max tokens", "最大输出 Token"))
                    .size(12.0)
                    .color(p.ink_secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.max_tokens)
                            .range(64..=MAX_ALLOWED_TOKENS)
                            .speed(32.0),
                    )
                    .changed()
                {
                    self.state.persist_settings();
                }
            });
        });

        if ui
            .checkbox(
                &mut self.state.verbose,
                lang.text("Show tool trace (verbose)", "显示工具执行轨迹 (verbose)"),
            )
            .changed()
        {
            self.state.persist_settings();
        }

        hairline(ui, p);

        let tools_title = match lang {
            UiLanguage::En => format!("REGISTERED TOOLS ({})", self.state.tool_specs.len()),
            UiLanguage::Zh => format!("已注册工具 ({})", self.state.tool_specs.len()),
        };
        section_heading(ui, &tools_title, p);
        for spec in &self.state.tool_specs {
            let tag_color = match spec.safety {
                ToolSafety::ReadOnly => p.ok_ink,
                ToolSafety::WorkspaceWrite => p.accent,
                ToolSafety::CommandExecution => p.warn_ink,
            };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&spec.name)
                        .monospace()
                        .strong()
                        .size(12.0)
                        .color(p.ink_primary),
                );
                ui.label(
                    RichText::new(format!("[{}]", safety_tag(spec.safety, lang)))
                        .monospace()
                        .size(10.5)
                        .color(tag_color),
                );
            });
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
                        RichText::new(lang.text("Message", "输入任务"))
                            .size(12.0)
                            .strong()
                            .color(p.ink_secondary),
                    );
                    let mode_color = match self.state.permission_mode {
                        PermissionMode::ReadOnly => p.ok_ink,
                        PermissionMode::Ask => p.accent,
                        PermissionMode::WorkspaceWrite => p.warn_ink,
                    };
                    ui.label(
                        RichText::new(format!(
                            "[{}]",
                            permission_short_badge(self.state.permission_mode, lang)
                        ))
                        .monospace()
                        .size(11.0)
                        .strong()
                        .color(mode_color),
                    );

                    if ui.available_width() >= 250.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(lang.text(
                                    "Enter send · Shift+Enter newline · Ctrl+N new",
                                    "Enter 发送 · Shift+Enter 换行 · Ctrl+N 新对话",
                                ))
                                .size(11.0)
                                .color(p.ink_secondary),
                            );
                        });
                    }
                });

                ui.add_space(4.0);

                let is_running = self.state.is_running();
                let can_submit = !is_running && !self.state.task_input.trim().is_empty();
                let mut trigger_run = false;

                // Intercept bare Enter (without Shift) before the multiline TextEdit inserts a newline.
                let composer_id = ui.make_persistent_id("main_task_composer");
                let enter_send = if ui.memory(|m| m.has_focus(composer_id)) {
                    ui.input_mut(|i| {
                        i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    })
                } else {
                    false
                };
                if enter_send && can_submit {
                    trigger_run = true;
                }

                ui.horizontal(|ui| {
                    let button_width = 96.0;
                    let input_width = (ui.available_width() - button_width - 10.0).max(160.0);
                    let edit = egui::TextEdit::multiline(&mut self.state.task_input)
                        .id(composer_id)
                        .desired_width(input_width)
                        .desired_rows(2)
                        .hint_text(lang.text(
                            "Describe a coding task, ask about files, or type /workspace, /ls, /read Cargo.toml...",
                            "描述开发任务、排查代码问题，或输入 /workspace、/ls、/read Cargo.toml...",
                        ));
                    let resp = ui.add(edit);

                    if self.state.needs_input_focus {
                        resp.request_focus();
                        self.state.needs_input_focus = false;
                    }

                    if is_running {
                        let stop_btn = egui::Button::new(
                            RichText::new(lang.text("Stop", "停止"))
                                .strong()
                                .size(13.5)
                                .color(p.error_ink),
                        )
                        .fill(p.error_bg)
                        .stroke(Stroke::new(1.0, p.error_border))
                        .corner_radius(CornerRadius::same(2))
                        .min_size(Vec2::new(button_width, 40.0));
                        if ui.add(stop_btn).clicked() {
                            self.state.cancel_in_flight();
                        }
                    } else {
                        let (btn_fg, btn_fill, btn_stroke) = if can_submit {
                            (p.accent_ink, p.accent, p.accent_hover)
                        } else {
                            (p.ink_secondary, p.code_bg, p.border)
                        };
                        let run_btn = egui::Button::new(
                            RichText::new(lang.text("Send", "发送"))
                                .strong()
                                .size(13.5)
                                .color(btn_fg),
                        )
                        .fill(btn_fill)
                        .stroke(Stroke::new(1.0, btn_stroke))
                        .corner_radius(CornerRadius::same(2))
                        .min_size(Vec2::new(button_width, 40.0));

                        if ui.add_enabled(can_submit, run_btn).clicked() {
                            trigger_run = true;
                            resp.request_focus();
                        }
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

            let mut approval_action: Option<ApprovalDecision> = None;
            let mut copied_event: Option<(String, String)> = None;

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let show_trace = self.state.verbose;
                    let last_copied = self.state.last_copied_token.as_deref();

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

                    if let Some(run) = self.state.in_flight.as_mut() {
                        if !self.state.entries.is_empty() {
                            hairline(ui, p);
                        }
                        render_in_flight(ui, run, show_trace, lang, p, &mut approval_action);
                    }
                });

            if let Some((token, text)) = copied_event {
                ui.ctx().copy_text(text);
                self.state.last_copied_token = Some(token);
            }
            if let Some(decision) = approval_action {
                self.state.respond_approval(decision);
            }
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
                    "Multi-turn workspace agent with directory/code search, line-ranged reading, diff-preview edits, and command execution gated by interactive approval.",
                    "支持多轮持续对话、代码检索、行号读文件、带 Diff 预览的编辑与可审批命令执行；配置与历史会话自动持久化。",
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
                    RichText::new(lang.text("Browse Tree (/ls)", "查看目录树 (/ls)")).size(13.0),
                )
                .clicked()
            {
                self.state.submit_task("/ls".to_string(), Some(ctx.clone()));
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
            if self.state.protocol == ApiProtocol::LocalRule
                && ui
                    .button(
                        RichText::new(lang.text("Connect LLM API", "连接大模型 API"))
                            .size(13.0)
                            .color(p.accent),
                    )
                    .clicked()
            {
                self.state.sidebar_tab = SidebarTab::Settings;
            }
        });

        ui.add_space(22.0);
        hairline(ui, p);
        ui.label(
            RichText::new(lang.text("AVAILABLE CAPABILITIES", "内置工作能力"))
                .size(11.0)
                .strong()
                .color(p.ink_secondary),
        );
        ui.add_space(6.0);
        for (name, detail_en, detail_zh) in [
            (
                "list_dir / search_files / read_file",
                "Inspect directory trees, search codebase text, and read files with line ranges",
                "浏览目录树、全库搜索代码、按行号精读源码文件",
            ),
            (
                "write_file / edit_file",
                "Apply workspace-confined edits with unified diff preview and approval",
                "在工作区安全写改代码，操作前展示完整 Diff 审批",
            ),
            (
                "run_command",
                "Run builds, checks, and tests inside the workspace with timeout & Stop button",
                "在工作区内执行构建与测试命令，支持超时控制与随时停止",
            ),
            (
                "Multi-turn Sessions & Encrypted Keys",
                "Resume conversations across restarts and optionally remember keys via OS encryption",
                "重启自动恢复多轮会话与配置，可选本机系统加密记住 API 密钥",
            ),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(name)
                        .monospace()
                        .strong()
                        .size(12.0)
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

fn render_in_flight(
    ui: &mut egui::Ui,
    run: &mut InFlightRun,
    show_trace: bool,
    lang: UiLanguage,
    p: Palette,
    approval_action: &mut Option<ApprovalDecision>,
) {
    let header_line = match lang {
        UiLanguage::En => format!("Running: {}", run.prompt),
        UiLanguage::Zh => format!("正在处理：{}", run.prompt),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("●").size(12.0).color(p.accent));
        ui.label(
            RichText::new(header_line)
                .size(14.0)
                .strong()
                .color(p.ink_primary),
        );
    });

    if run.current_step > 0 || run.active_tool.is_some() {
        let detail = if let Some(ref tool) = run.active_tool {
            match lang {
                UiLanguage::En => format!("Step {}/{} · running `{tool}`...", run.current_step, run.max_steps),
                UiLanguage::Zh => format!("第 {}/{} 步 · 正在调用 `{tool}`...", run.current_step, run.max_steps),
            }
        } else {
            match lang {
                UiLanguage::En => format!("Step {}/{} · waiting for model...", run.current_step, run.max_steps),
                UiLanguage::Zh => format!("第 {}/{} 步 · 等待模型思考...", run.current_step, run.max_steps),
            }
        };
        ui.label(RichText::new(detail).monospace().size(11.5).color(p.ink_secondary));
    }

    for note in &run.live_notes {
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(RichText::new(note).size(12.5).color(p.ink_secondary)).wrap(),
        );
    }

    if show_trace && !run.live_steps.is_empty() {
        ui.add_space(6.0);
        render_steps_panel(ui, 0, &run.live_steps, lang, p);
    }

    if let Some(pending) = run.pending_approval.as_mut() {
        ui.add_space(10.0);
        render_approval_card(ui, pending, lang, p, approval_action);
    }
}

fn render_approval_card(
    ui: &mut egui::Ui,
    pending: &mut PendingApproval,
    lang: UiLanguage,
    p: Palette,
    approval_action: &mut Option<ApprovalDecision>,
) {
    let req = &pending.request;
    egui::Frame::new()
        .fill(p.warn_bg)
        .stroke(Stroke::new(1.0, p.warn_border))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(lang.text("APPROVAL REQUIRED", "需要你确认"))
                        .size(11.5)
                        .strong()
                        .color(p.warn_ink),
                );
                ui.label(
                    RichText::new(&req.summary)
                        .monospace()
                        .strong()
                        .size(12.5)
                        .color(p.ink_primary),
                );
            });

            if req.safety == ToolSafety::CommandExecution {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(lang.text(
                            "Warning: Shell commands run with your OS user permissions and are not OS-sandboxed to the workspace.",
                            "注意：Shell 命令将以当前系统用户权限执行，不受工作区路径沙箱限制，请确认命令安全后再同意。",
                        ))
                        .size(11.5)
                        .color(p.warn_ink),
                    )
                    .wrap(),
                );
            }

            ui.add_space(6.0);
            egui::Frame::new()
                .fill(p.code_bg)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt(("approval_detail", req.id))
                        .max_height(220.0)
                        .show(ui, |ui| {
                            render_diff_or_code_lines(ui, &req.detail, p);
                        });
                });

            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut pending.deny_note)
                    .desired_width(f32::INFINITY)
                    .hint_text(lang.text(
                        "Optional feedback if denying...",
                        "如果拒绝，可顺手写一句调整建议（可选）...",
                    )),
            );

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let approve_btn = egui::Button::new(
                    RichText::new(lang.text("Approve Once", "本次同意"))
                        .strong()
                        .size(12.5)
                        .color(p.accent_ink),
                )
                .fill(p.accent)
                .stroke(Stroke::new(1.0, p.accent_hover))
                .corner_radius(CornerRadius::same(2));
                if ui.add(approve_btn).clicked() {
                    *approval_action = Some(ApprovalDecision::ApproveOnce);
                }

                let session_label = match req.safety {
                    ToolSafety::WorkspaceWrite => {
                        lang.text("Allow Edits This Session", "本会话放行写入")
                    }
                    ToolSafety::CommandExecution => {
                        lang.text("Allow Commands This Session", "本会话放行命令")
                    }
                    ToolSafety::ReadOnly => lang.text("Allow", "放行"),
                };
                if ui.button(RichText::new(session_label).size(12.5)).clicked() {
                    *approval_action = Some(ApprovalDecision::ApproveCategoryForSession);
                }

                let deny_btn = egui::Button::new(
                    RichText::new(lang.text("Deny", "拒绝"))
                        .strong()
                        .size(12.5)
                        .color(p.error_ink),
                )
                .fill(p.error_bg)
                .stroke(Stroke::new(1.0, p.error_border))
                .corner_radius(CornerRadius::same(2));
                if ui.add(deny_btn).clicked() {
                    let note = pending.deny_note.trim();
                    let reason = (!note.is_empty()).then(|| note.to_string());
                    *approval_action = Some(ApprovalDecision::Deny(reason));
                }
            });
        });
}

fn render_entry(
    ui: &mut egui::Ui,
    entry: &TranscriptEntry,
    show_trace: bool,
    last_copied_token: Option<&str>,
    lang: UiLanguage,
    p: Palette,
    copied_event: &mut Option<(String, String)>,
) {
    let entry_copy_token = format!("entry-{}", entry.id);

    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        let copy_text = match &entry.outcome {
            EntryOutcome::Success { answer, .. } => Some(answer.clone()),
            EntryOutcome::Error(err) => Some(err.clone()),
            EntryOutcome::Cancelled { .. } => None,
        };
        if let Some(text) = copy_text {
            let copy_label = if last_copied_token == Some(entry_copy_token.as_str()) {
                lang.text("Copied", "已复制")
            } else {
                lang.text("Copy", "复制")
            };
            if ui.small_button(copy_label).clicked() {
                *copied_event = Some((entry_copy_token.clone(), text));
            }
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
            EntryOutcome::Cancelled { .. } => {
                ui.label(
                    RichText::new(lang.text("Cancelled", "已停止"))
                        .size(12.0)
                        .strong()
                        .color(p.warn_ink),
                );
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
                render_steps_panel(ui, entry.id, steps, lang, p);
                ui.add_space(6.0);
            }
            render_structured_answer(ui, entry.id, answer, last_copied_token, lang, p, copied_event);
        }
        EntryOutcome::Cancelled { steps } => {
            if show_trace && !steps.is_empty() {
                render_steps_panel(ui, entry.id, steps, lang, p);
                ui.add_space(6.0);
            }
            egui::Frame::new()
                .fill(p.warn_bg)
                .stroke(Stroke::new(1.0, p.warn_border))
                .corner_radius(CornerRadius::same(2))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(lang.text(
                            "Run stopped by user. Conversation history remains consistent.",
                            "本次执行已由你手动停止，对话上下文保持完整。",
                        ))
                        .size(12.5)
                        .color(p.warn_ink),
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

fn render_steps_panel(
    ui: &mut egui::Ui,
    entry_id: usize,
    steps: &[StepRecord],
    lang: UiLanguage,
    p: Palette,
) {
    let tool_steps: Vec<&StepRecord> = steps
        .iter()
        .filter(|s| s.action != "final_answer")
        .collect();
    if tool_steps.is_empty() {
        return;
    }

    egui::Frame::new()
        .fill(p.chrome_bg)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            for (i, step) in tool_steps.iter().enumerate() {
                let title_core = step.summary.as_deref().unwrap_or(&step.action);
                let status_suffix = if step.is_error {
                    lang.text("error", "失败")
                } else {
                    lang.text("ok", "成功")
                };
                let label_color = if step.is_error { p.error_ink } else { p.accent };
                let heading = RichText::new(format!(
                    "[step {}] {} · {}",
                    step.step, title_core, status_suffix
                ))
                .monospace()
                .size(11.5)
                .color(label_color);

                if let Some(obs) = step.observation.as_deref().filter(|s| !s.trim().is_empty()) {
                    egui::CollapsingHeader::new(heading)
                        .id_salt(("step_obs", entry_id, i))
                        .default_open(false)
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(p.code_bg)
                                .stroke(Stroke::new(1.0, p.border))
                                .corner_radius(CornerRadius::same(2))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    render_diff_or_code_lines(ui, obs, p);
                                });
                        });
                } else {
                    ui.add(egui::Label::new(heading).wrap());
                }
            }
        });
}

enum AnswerBlock<'a> {
    Text(&'a str),
    Code { lang_tag: &'a str, body: &'a str },
}

fn split_fenced_blocks(input: &str) -> Vec<AnswerBlock<'_>> {
    let mut blocks = Vec::new();
    let mut rest = input;

    while let Some(open_idx) = rest.find("```") {
        let before = &rest[..open_idx];
        if !before.trim().is_empty() {
            blocks.push(AnswerBlock::Text(before.trim_matches('\n')));
        }
        let after_open = &rest[open_idx + 3..];
        let (lang_tag, code_start) = match after_open.find('\n') {
            Some(nl) => (after_open[..nl].trim(), &after_open[nl + 1..]),
            None => ("", after_open),
        };
        if let Some(close_idx) = code_start.find("```") {
            let body = code_start[..close_idx].trim_end_matches('\n');
            blocks.push(AnswerBlock::Code { lang_tag, body });
            rest = &code_start[close_idx + 3..];
            if let Some(stripped) = rest.strip_prefix('\n') {
                rest = stripped;
            }
        } else {
            blocks.push(AnswerBlock::Code {
                lang_tag,
                body: code_start.trim_end_matches('\n'),
            });
            return blocks;
        }
    }

    if !rest.trim().is_empty() {
        blocks.push(AnswerBlock::Text(rest.trim_matches('\n')));
    }
    blocks
}

fn render_structured_answer(
    ui: &mut egui::Ui,
    entry_id: usize,
    answer: &str,
    last_copied_token: Option<&str>,
    lang: UiLanguage,
    p: Palette,
    copied_event: &mut Option<(String, String)>,
) {
    let blocks = split_fenced_blocks(answer);
    if blocks.is_empty() {
        return;
    }

    egui::Frame::new()
        .fill(p.code_bg)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            let max_w = ui.available_width();
            ui.set_min_width(max_w);
            ui.set_max_width(max_w);
            for (idx, block) in blocks.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(6.0);
                }
                match block {
                    AnswerBlock::Text(text) => {
                        ui.add(
                            egui::Label::new(
                                RichText::new(*text).size(13.0).color(p.ink_primary),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    }
                    AnswerBlock::Code { lang_tag, body } => {
                        let code_token = format!("code-{entry_id}-{idx}");
                        egui::Frame::new()
                            .fill(p.chrome_bg)
                            .stroke(Stroke::new(1.0, p.border))
                            .corner_radius(CornerRadius::same(2))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                let inner_w = ui.available_width();
                                ui.set_min_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(inner_w, 20.0),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let lbl = if last_copied_token == Some(code_token.as_str())
                                        {
                                            lang.text("Copied", "已复制")
                                        } else {
                                            lang.text("Copy", "复制")
                                        };
                                        if ui.small_button(lbl).clicked() {
                                            *copied_event =
                                                Some((code_token.clone(), (*body).to_string()));
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let tag = if lang_tag.is_empty() {
                                                    "code"
                                                } else {
                                                    lang_tag
                                                };
                                                ui.label(
                                                    RichText::new(tag)
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(p.ink_secondary),
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.add_space(4.0);
                                render_diff_or_code_lines(ui, body, p);
                            });
                    }
                }
            }
        });
}

fn render_diff_or_code_lines(ui: &mut egui::Ui, text: &str, p: Palette) {
    let looks_like_diff = text.contains("\n+++ ") || text.starts_with("--- a/");
    if !looks_like_diff {
        ui.add(
            egui::Label::new(
                RichText::new(text)
                    .monospace()
                    .size(12.0)
                    .color(p.ink_primary),
            )
            .selectable(true)
            .wrap(),
        );
        return;
    }

    for line in text.lines() {
        let color = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@")
        {
            p.accent
        } else if line.starts_with('+') {
            p.ok_ink
        } else if line.starts_with('-') {
            p.error_ink
        } else {
            p.ink_primary
        };
        ui.add(
            egui::Label::new(RichText::new(line).monospace().size(12.0).color(color))
                .selectable(true)
                .wrap(),
        );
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

/// Launches the native desktop GUI window with default language and persistence.
pub fn launch(config: AgentConfig, startup_notice: Option<String>) -> crate::Result<()> {
    launch_with_overrides(
        config,
        startup_notice,
        UiLanguage::default(),
        StartupOverrides::default(),
    )
}

/// Launches the native desktop GUI window with an explicit initial [`UiLanguage`].
pub fn launch_with_language(
    config: AgentConfig,
    startup_notice: Option<String>,
    language: UiLanguage,
) -> crate::Result<()> {
    let overrides = StartupOverrides {
        language: true,
        ..StartupOverrides::default()
    };
    launch_with_overrides(config, startup_notice, language, overrides)
}

/// Launches the native desktop GUI window, loading persisted user settings and
/// applying explicit CLI/environment `overrides` on top.
pub fn launch_with_overrides(
    config: AgentConfig,
    startup_notice: Option<String>,
    language: UiLanguage,
    overrides: StartupOverrides,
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
        Box::new(move |_cc| {
            Ok(Box::new(DesktopApp::new(
                config,
                startup_notice,
                language,
                overrides,
            )))
        }),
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
    fn gui_state_runs_multi_turn_and_persists_sessions_and_settings() {
        let temp_dir = env::temp_dir().join(format!(
            "leuild-gui-persist-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_dir);

        let store = LocalStorage::with_root(&temp_dir);
        let mut state = GuiState::with_storage(
            AgentConfig::default(),
            None,
            UiLanguage::En,
            StartupOverrides::default(),
            store.clone(),
        );
        state.toggle_language();
        state.set_permission_mode(PermissionMode::WorkspaceWrite);
        state.submit_task("/echo first-turn".to_string(), None);
        wait_for_worker(&mut state);
        assert_eq!(state.entries.len(), 1);

        state.submit_task("/echo second-turn".to_string(), None);
        wait_for_worker(&mut state);
        assert_eq!(state.entries.len(), 2);
        assert_eq!(state.session_list.len(), 1);
        let saved_id = state.active_session_id.clone();

        // Reload in a fresh GuiState and verify language, mode, and both turns restored.
        let reloaded = GuiState::with_storage(
            AgentConfig::default(),
            None,
            UiLanguage::En,
            StartupOverrides::default(),
            store,
        );
        assert_eq!(reloaded.language, UiLanguage::Zh);
        assert_eq!(reloaded.permission_mode, PermissionMode::WorkspaceWrite);
        assert_eq!(reloaded.active_session_id, saved_id);
        assert_eq!(reloaded.entries.len(), 2);
        assert_eq!(reloaded.entries[1].prompt, "/echo second-turn");

        let _ = std::fs::remove_dir_all(&temp_dir);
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

    #[test]
    fn base_url_origin_change_isolates_api_keys_and_workspace_change_resets_grants() {
        let mut state = GuiState::new(AgentConfig::default(), None);
        state.set_protocol(ApiProtocol::OpenAiCompatible);
        state.api_key_input = "sk-openai-default".to_string();
        state.save_current_api_key_if_remembered();

        state.api_base_url_input = "https://proxy.example.invalid/v1".to_string();
        state.handle_base_url_changed();
        assert!(
            state.api_key_input.is_empty(),
            "switching origin must not carry over another host's API key"
        );

        state.api_key_input = "sk-proxy-only".to_string();
        state.api_base_url_input.clear();
        state.handle_base_url_changed();
        assert_eq!(state.api_key_input, "sk-openai-default");

        state.session_approvals.allow_workspace_writes = true;
        state.workspace_input = "Cargo.toml".to_string();
        let _ = state.workspace_status();
        assert!(
            !state.session_approvals.allow_workspace_writes,
            "changing workspace must revoke session write grants"
        );
    }

    #[test]
    fn split_fenced_blocks_separates_prose_and_code() {
        let md = "Intro line.\n\n```rust\nfn main() {}\n```\n\nDone.";
        let blocks = split_fenced_blocks(md);
        assert_eq!(blocks.len(), 3);
        assert!(matches!(blocks[0], AnswerBlock::Text("Intro line.")));
        assert!(matches!(
            blocks[1],
            AnswerBlock::Code {
                lang_tag: "rust",
                body: "fn main() {}"
            }
        ));
        assert!(matches!(blocks[2], AnswerBlock::Text("Done.")));
    }
}

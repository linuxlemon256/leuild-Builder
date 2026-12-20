use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::agent::StepRecord;
use crate::config::{
    ApiProtocol, DEFAULT_AGENT_NAME, DEFAULT_MAX_STEPS, DEFAULT_MAX_TOKENS, DEFAULT_MODEL,
    DEFAULT_SERVER_BIND, DEFAULT_TIMEOUT_SECS, PermissionMode,
};
use crate::error::{AgentError, Result};
use crate::provider::Message;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DPAPI_TIMEOUT: Duration = Duration::from_secs(15);

/// Computes a normalized credential storage scope bound to both `(protocol, origin)`
/// so changing an endpoint's base URL never reuses another host's API key.
pub fn credential_scope_key(protocol: ApiProtocol, custom_base_url: &str) -> String {
    let raw = custom_base_url.trim();
    let effective = if raw.is_empty() {
        protocol.default_base_url()
    } else {
        raw
    };
    let origin = extract_origin(effective);
    format!("{}@{origin}", protocol.as_str())
}

fn extract_origin(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    let (scheme, rest) = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("https://") {
        ("https", &trimmed[8..])
    } else if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("http://") {
        ("http", &trimmed[7..])
    } else {
        return trimmed.to_ascii_lowercase();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    format!("{scheme}://{}", host_port.to_ascii_lowercase())
}

/// Status of a persisted user/assistant turn in a desktop chat session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    #[default]
    Ok,
    Error,
    Cancelled,
}

/// Single rendered turn saved inside a [`ChatSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredTurn {
    pub id: usize,
    pub prompt: String,
    #[serde(default)]
    pub status: TurnStatus,
    pub answer: String,
    #[serde(default)]
    pub steps: Vec<StepRecord>,
}

/// Full persisted multi-turn conversation (both LLM context and rendered UI turns).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSession {
    pub id: String,
    pub title: String,
    pub created_unix_secs: u64,
    pub updated_unix_secs: u64,
    #[serde(default)]
    pub workspace_root: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub turns: Vec<StoredTurn>,
}

impl ChatSession {
    pub fn new(workspace_root: impl Into<String>) -> Self {
        let now = unix_now_secs();
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("chat-{now}-{}-{seq}", std::process::id());
        Self {
            id,
            title: String::new(),
            created_unix_secs: now,
            updated_unix_secs: now,
            workspace_root: workspace_root.into(),
            messages: Vec::new(),
            turns: Vec::new(),
        }
    }

    /// Generates a concise title from the first prompt if still untitled.
    pub fn ensure_title_from_prompt(&mut self, prompt: &str) {
        if !self.title.trim().is_empty() {
            return;
        }
        let first_line = prompt
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("New Chat");
        let mut chars = first_line.chars();
        let head: String = chars.by_ref().take(42).collect();
        self.title = if chars.next().is_some() {
            format!("{head}...")
        } else {
            head
        };
    }

    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            updated_unix_secs: self.updated_unix_secs,
            turn_count: self.turns.len(),
        }
    }
}

/// Lightweight session metadata shown in the sidebar list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub updated_unix_secs: u64,
    pub turn_count: usize,
}

/// Non-secret user preferences persisted in `settings.json`.
/// API keys and auth tokens are NEVER written to this struct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default = "default_agent_name")]
    pub agent_name: String,
    #[serde(default)]
    pub workspace_root: String,
    #[serde(default)]
    pub protocol: ApiProtocol,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub api_base_url: String,
    #[serde(default)]
    pub per_protocol_models: BTreeMap<String, String>,
    #[serde(default)]
    pub per_protocol_base_urls: BTreeMap<String, String>,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "default_true")]
    pub verbose: bool,
    #[serde(default)]
    pub dark_mode: bool,
    #[serde(default = "default_lang")]
    pub language: String,
    #[serde(default)]
    pub remember_api_keys: bool,
    #[serde(default = "default_server_bind")]
    pub server_bind: String,
    #[serde(default)]
    pub active_session_id: Option<String>,
}

fn default_agent_name() -> String {
    DEFAULT_AGENT_NAME.to_string()
}
fn default_model() -> String {
    DEFAULT_MODEL.to_string()
}
fn default_max_steps() -> usize {
    DEFAULT_MAX_STEPS
}
fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}
fn default_max_tokens() -> u32 {
    DEFAULT_MAX_TOKENS
}
fn default_true() -> bool {
    true
}
fn default_lang() -> String {
    "en".to_string()
}
fn default_server_bind() -> String {
    DEFAULT_SERVER_BIND.to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            agent_name: default_agent_name(),
            workspace_root: String::new(),
            protocol: ApiProtocol::LocalRule,
            model: default_model(),
            api_base_url: String::new(),
            per_protocol_models: BTreeMap::new(),
            per_protocol_base_urls: BTreeMap::new(),
            permission_mode: PermissionMode::Ask,
            max_steps: DEFAULT_MAX_STEPS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_tokens: DEFAULT_MAX_TOKENS,
            verbose: true,
            dark_mode: false,
            language: default_lang(),
            remember_api_keys: false,
            server_bind: default_server_bind(),
            active_session_id: None,
        }
    }
}

/// Manages local user-scoped persistence for settings, chat sessions, and
/// optional encrypted API keys (strictly outside project repositories).
#[derive(Debug, Clone)]
pub struct LocalStorage {
    root_dir: PathBuf,
}

impl LocalStorage {
    /// Creates a storage handle rooted at the OS user config/data directory.
    pub fn default_user_dir() -> Self {
        Self {
            root_dir: resolve_default_app_data_dir(),
        }
    }

    /// Creates a storage handle rooted at an explicit directory (ideal for tests).
    pub fn with_root(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn settings_path(&self) -> PathBuf {
        self.root_dir.join("settings.json")
    }

    fn sessions_dir(&self) -> PathBuf {
        self.root_dir.join("sessions")
    }

    fn session_path(&self, id: &str) -> Result<PathBuf> {
        validate_session_id(id)?;
        Ok(self.sessions_dir().join(format!("{id}.json")))
    }

    fn secrets_path(&self) -> PathBuf {
        if cfg!(windows) {
            self.root_dir.join("secrets.dpapi")
        } else {
            self.root_dir.join("secrets.json")
        }
    }

    pub fn load_settings(&self) -> Result<Option<AppSettings>> {
        let path = self.settings_path();
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: AppSettings = serde_json::from_str(&raw).map_err(|err| {
            AgentError::Config(format!(
                "failed to parse saved settings '{}': {err}",
                path.display()
            ))
        })?;
        Ok(Some(parsed))
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let json = serde_json::to_string_pretty(settings)
            .map_err(|err| AgentError::Config(format!("failed to serialize settings: {err}")))?;
        write_atomic(&self.settings_path(), json.as_bytes(), false)
    }

    pub fn save_session(&self, session: &ChatSession) -> Result<()> {
        let path = self.session_path(&session.id)?;
        let json = serde_json::to_string_pretty(session)
            .map_err(|err| AgentError::Config(format!("failed to serialize session: {err}")))?;
        write_atomic(&path, json.as_bytes(), false)
    }

    pub fn load_session(&self, id: &str) -> Result<Option<ChatSession>> {
        let path = self.session_path(id)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let parsed: ChatSession = serde_json::from_str(&raw).map_err(|err| {
            AgentError::Config(format!(
                "failed to parse saved session '{}': {err}",
                path.display()
            ))
        })?;
        if parsed.id != id {
            return Err(AgentError::Config(format!(
                "session file '{}' has mismatched internal id '{}'",
                path.display(),
                parsed.id
            )));
        }
        Ok(Some(parsed))
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let path = self.session_path(id)?;
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        let dir = self.sessions_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut summaries = Vec::new();
        for entry_res in fs::read_dir(&dir)? {
            let Ok(entry) = entry_res else { continue };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_session_id(stem).is_err() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(session) = serde_json::from_str::<ChatSession>(&raw)
                && session.id == stem
            {
                summaries.push(session.summary());
            }
        }
        summaries.sort_by(|a, b| {
            b.updated_unix_secs
                .cmp(&a.updated_unix_secs)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(summaries)
    }

    /// Loads per-protocol remembered API keys using Windows DPAPI (`CurrentUser`) on Windows
    /// or `0600` owner-only JSON on Unix.
    pub fn load_api_keys(&self) -> Result<BTreeMap<String, String>> {
        let path = self.secrets_path();
        if !path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            return Ok(BTreeMap::new());
        }

        #[cfg(windows)]
        let plain_json = dpapi_unprotect_string(raw.trim())?;

        #[cfg(not(windows))]
        let plain_json = raw;

        let map: BTreeMap<String, String> = serde_json::from_str(&plain_json).map_err(|err| {
            AgentError::Config(format!("failed to decode saved API keys: {err}"))
        })?;
        Ok(map)
    }

    /// Saves per-protocol remembered API keys protected by Windows DPAPI (`CurrentUser`)
    /// or `0600` owner-only permissions on Unix. Empty maps delete the secret file.
    pub fn save_api_keys(&self, keys: &BTreeMap<String, String>) -> Result<()> {
        let cleaned: BTreeMap<String, String> = keys
            .iter()
            .filter_map(|(k, v)| {
                let tv = v.trim();
                if tv.is_empty() {
                    None
                } else {
                    Some((k.clone(), tv.to_string()))
                }
            })
            .collect();

        if cleaned.is_empty() {
            return self.clear_api_keys();
        }

        let json = serde_json::to_string(&cleaned)
            .map_err(|err| AgentError::Config(format!("failed to serialize API keys: {err}")))?;

        #[cfg(windows)]
        {
            let protected = dpapi_protect_string(&json)?;
            write_atomic(&self.secrets_path(), protected.as_bytes(), false)?;
        }

        #[cfg(not(windows))]
        {
            write_atomic(&self.secrets_path(), json.as_bytes(), true)?;
        }

        Ok(())
    }

    pub fn clear_api_keys(&self) -> Result<()> {
        let path = self.secrets_path();
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resolve_default_app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(appdata).join("leuild-builder");
        }
        if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("leuild-builder");
        }
        if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return PathBuf::from(profile).join(".leuild-builder");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("leuild-builder");
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("leuild-builder");
        }
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".config").join("leuild-builder");
        }
    }
    PathBuf::from(".leuild-builder-data")
}

fn validate_session_id(id: &str) -> Result<()> {
    let is_windows_reserved = matches!(
        id.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if id.is_empty()
        || id.len() > 64
        || is_windows_reserved
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(AgentError::InvalidInput(format!(
            "invalid session identifier: '{id}'"
        )));
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8], owner_only_secret: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if owner_only_secret {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
    }
    let _ = owner_only_secret;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data");
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{seq}-{nanos}",
        std::process::id()
    ));

    let write_res: Result<()> = (|| {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if owner_only_secret {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if fs::rename(&tmp_path, path).is_ok() {
        return Ok(());
    }

    // On Windows, `rename` fails when destination exists. Preserve the existing file
    // in a backup sibling first so a failed rename never destroys existing data.
    let backup_path = path.with_file_name(format!(
        ".{file_name}.bak-{}-{seq}-{nanos}",
        std::process::id()
    ));
    let had_existing = path.exists();
    if had_existing {
        if let Err(err) = fs::rename(path, &backup_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(AgentError::Io(err));
        }
    }

    match fs::rename(&tmp_path, path) {
        Ok(()) => {
            if had_existing {
                let _ = fs::remove_file(&backup_path);
            }
            Ok(())
        }
        Err(err) => {
            if had_existing {
                let _ = fs::rename(&backup_path, path);
            }
            let _ = fs::remove_file(&tmp_path);
            Err(AgentError::Io(err))
        }
    }
}

/// Encrypts UTF-8 text with Windows CurrentUser DPAPI via hidden PowerShell stdin/stdout
/// using pure-ASCII Base64 framing (avoids codepage issues and never exposes secrets in argv).
#[cfg(windows)]
fn dpapi_protect_string(plaintext: &str) -> Result<String> {
    let input_b64 = base64_encode(plaintext.as_bytes());
    let script = concat!(
        "Add-Type -AssemblyName System.Security; ",
        "$b64 = [Console]::In.ReadToEnd().Trim(); ",
        "$bytes = [Convert]::FromBase64String($b64); ",
        "$enc = [System.Security.Cryptography.ProtectedData]::Protect(",
        "$bytes, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser); ",
        "[Console]::Out.Write([Convert]::ToBase64String($enc))"
    );
    let out = run_hidden_powershell_pipe(script, &input_b64)?;
    if out.is_empty() {
        return Err(AgentError::Config(
            "Windows DPAPI encryption returned an empty payload".to_string(),
        ));
    }
    Ok(out)
}

#[cfg(windows)]
fn dpapi_unprotect_string(ciphertext_b64: &str) -> Result<String> {
    let script = concat!(
        "Add-Type -AssemblyName System.Security; ",
        "$b64 = [Console]::In.ReadToEnd().Trim(); ",
        "if (-not $b64) { exit 0 }; ",
        "$enc = [Convert]::FromBase64String($b64); ",
        "$bytes = [System.Security.Cryptography.ProtectedData]::Unprotect(",
        "$enc, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser); ",
        "[Console]::Out.Write([Convert]::ToBase64String($bytes))"
    );
    let plain_b64 = run_hidden_powershell_pipe(script, ciphertext_b64)?;
    if plain_b64.is_empty() {
        return Err(AgentError::Config(
            "Windows DPAPI decryption returned an empty payload".to_string(),
        ));
    }
    let bytes = base64_decode(plain_b64.trim()).ok_or_else(|| {
        AgentError::Config("saved Windows DPAPI secret payload was corrupted".to_string())
    })?;
    String::from_utf8(bytes)
        .map_err(|err| AgentError::Config(format!("decoded secret is not valid UTF-8: {err}")))
}

#[cfg(windows)]
fn resolve_windows_powershell() -> PathBuf {
    let sys_root = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let full = sys_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if full.is_file() {
        full
    } else {
        PathBuf::from("powershell.exe")
    }
}

#[cfg(windows)]
fn run_hidden_powershell_pipe(script: &str, stdin_ascii: &str) -> Result<String> {
    let mut cmd = ProcessCommand::new(resolve_windows_powershell());
    cmd.arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn().map_err(|err| {
        AgentError::Config(format!(
            "failed to invoke Windows DPAPI helper: {err}"
        ))
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_ascii.as_bytes())?;
    }

    let mut stdout_reader = child.stdout.take();
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_reader {
            let _ = r.by_ref().take(256 * 1024).read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_reader = child.stderr.take();
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_reader {
            let _ = r.by_ref().take(16 * 1024).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + DPAPI_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(AgentError::Config(
                        "Windows DPAPI helper timed out".to_string(),
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AgentError::Config(format!(
                    "Windows DPAPI helper wait failed: {err}"
                )));
            }
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let _stderr_bytes = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        return Err(AgentError::Config(format!(
            "Windows DPAPI protection failed (exit code {:?})",
            status.code()
        )));
    }

    Ok(String::from_utf8_lossy(&stdout_bytes).trim().to_string())
}

#[cfg(any(windows, test))]
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(any(windows, test))]
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_storage(tag: &str) -> LocalStorage {
        let dir = env::temp_dir().join(format!(
            "leuild-storage-test-{tag}-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        LocalStorage::with_root(dir)
    }

    #[test]
    fn base64_round_trip_handles_utf8_and_padding() {
        for sample in ["", "a", "ab", "abc", "hello 你好 世界 🔑", "{\"openai\":\"sk-123\"}"] {
            let enc = base64_encode(sample.as_bytes());
            let dec = base64_decode(&enc).expect("should decode");
            assert_eq!(String::from_utf8(dec).unwrap(), sample);
        }
    }

    #[test]
    fn settings_and_sessions_persist_and_reject_traversal_ids() {
        let store = temp_storage("settings");
        let mut settings = AppSettings::default();
        settings.protocol = ApiProtocol::OpenAiCompatible;
        settings.model = "gpt-4o-mini".to_string();
        settings.permission_mode = PermissionMode::WorkspaceWrite;
        settings.dark_mode = true;
        settings.language = "zh".to_string();
        store.save_settings(&settings).expect("save settings");

        let loaded = store
            .load_settings()
            .expect("load settings")
            .expect("settings should exist");
        assert_eq!(loaded, settings);

        let mut session = ChatSession::new(".");
        session.ensure_title_from_prompt("Inspect Cargo.toml and fix warnings");
        session.messages.push(Message::user("hi"));
        session.messages.push(Message::assistant("hello"));
        session.turns.push(StoredTurn {
            id: 1,
            prompt: "hi".to_string(),
            status: TurnStatus::Ok,
            answer: "hello".to_string(),
            steps: Vec::new(),
        });
        store.save_session(&session).expect("save session");

        let list = store.list_sessions().expect("list sessions");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, session.id);
        assert_eq!(list[0].turn_count, 1);

        let reloaded = store
            .load_session(&session.id)
            .expect("load session")
            .expect("session exists");
        assert_eq!(reloaded, session);

        assert!(store.load_session("../escape").is_err());
        assert!(store.load_session("CON").is_err());
        assert!(store.load_session("nul").is_err());

        // Mismatched internal ID in a session file must be rejected on load and skipped in listing.
        let spoofed_path = store.sessions_dir().join("legit-name.json");
        let spoofed = serde_json::json!({
            "id": "other-id",
            "title": "spoof",
            "created_unix_secs": 1,
            "updated_unix_secs": 1,
            "workspace_root": ".",
            "messages": [],
            "turns": []
        });
        fs::write(&spoofed_path, spoofed.to_string()).expect("write spoofed session");
        assert!(store.load_session("legit-name").is_err());
        assert!(
            store
                .list_sessions()
                .unwrap()
                .iter()
                .all(|s| s.id != "other-id")
        );
        let _ = fs::remove_file(&spoofed_path);

        assert_ne!(
            credential_scope_key(ApiProtocol::OpenAiCompatible, ""),
            credential_scope_key(ApiProtocol::OpenAiCompatible, "http://127.0.0.1:11434/v1")
        );

        store.delete_session(&session.id).expect("delete session");
        assert!(store.list_sessions().unwrap().is_empty());

        let _ = fs::remove_dir_all(store.root_dir());
    }

    #[test]
    fn api_keys_round_trip_encrypted_on_disk_and_clear_cleanly() {
        let store = temp_storage("secrets");
        let mut keys = BTreeMap::new();
        keys.insert("openai".to_string(), "sk-test-secret-xyz-999".to_string());
        keys.insert("gemini".to_string(), "AIza-test-key-456".to_string());

        store.save_api_keys(&keys).expect("save keys");

        // On Windows, verify the file on disk does NOT contain plaintext keys.
        #[cfg(windows)]
        {
            let on_disk = fs::read_to_string(store.secrets_path()).expect("read dpapi file");
            assert!(!on_disk.contains("sk-test-secret-xyz-999"));
            assert!(!on_disk.contains("AIza-test-key-456"));
        }

        let loaded = store.load_api_keys().expect("load keys");
        assert_eq!(loaded, keys);

        store.clear_api_keys().expect("clear keys");
        assert!(store.load_api_keys().unwrap().is_empty());

        let _ = fs::remove_dir_all(store.root_dir());
    }
}

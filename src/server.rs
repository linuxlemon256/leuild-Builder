use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{Agent, StepRecord};
use crate::config::{
    AgentConfig, DEFAULT_SERVER_BIND, MAX_ALLOWED_STEPS, PermissionMode, validate_model_name,
};
use crate::error::{AgentError, Result};
use crate::llm::DynamicProvider;
use crate::tools::ToolRegistry;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_REQUESTS: usize = 16;
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const BUSY_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// Configuration for the local HTTP/1.1 API server.
#[derive(Clone)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub auth_token: Option<String>,
    pub agent_config: AgentConfig,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_state = if self.auth_token.as_deref().is_some_and(|t| !t.is_empty()) {
            "<redacted>"
        } else {
            "<unset>"
        };
        f.debug_struct("ServerConfig")
            .field("bind_addr", &self.bind_addr)
            .field("auth_token", &token_state)
            .field("agent_config", &self.agent_config)
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: DEFAULT_SERVER_BIND.to_string(),
            auth_token: None,
            agent_config: AgentConfig::default(),
        }
    }
}

/// Handle to a running local HTTP API server. Automatically stops and releases
/// the listening socket when dropped.
pub struct ServerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerHandle")
            .field("addr", &self.addr)
            .field("running", &self.is_running())
            .finish()
    }
}

impl ServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => format!("http://127.0.0.1:{}", self.addr.port()),
            IpAddr::V6(ip) if ip.is_unspecified() => format!("http://[::1]:{}", self.addr.port()),
            IpAddr::V6(ip) => format!("http://[{ip}]:{}", self.addr.port()),
            IpAddr::V4(ip) => format!("http://{ip}:{}", self.addr.port()),
        }
    }

    pub fn is_running(&self) -> bool {
        !self.shutdown.load(Ordering::Acquire) && self.listener_thread.is_some()
    }

    /// Gracefully stops the listener thread and releases the bound TCP port.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let wake_ip = match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            other => other,
        };
        let wake_addr = SocketAddr::new(wake_ip, self.addr.port());
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(250));
        if let Some(handle) = self.listener_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SharedState {
    auth_token: Option<String>,
    loopback_only: bool,
    agent_config: AgentConfig,
    in_flight: AtomicUsize,
}

#[derive(Debug, Deserialize)]
struct RunRequestBody {
    task: String,
    #[serde(default)]
    max_steps: Option<usize>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Serialize)]
struct RunResponseBody {
    ok: bool,
    provider: String,
    model: String,
    final_answer: String,
    steps: Vec<StepRecord>,
}

struct HttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    extra_headers: Vec<(&'static str, &'static str)>,
    body: Value,
}

impl HttpResponse {
    fn json(status: u16, reason: &'static str, body: Value) -> Self {
        Self {
            status,
            reason,
            extra_headers: Vec::new(),
            body,
        }
    }

    fn error(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self::json(
            status,
            reason,
            json!({
                "ok": false,
                "error": message.into(),
            }),
        )
    }
}

/// Starts the local HTTP/1.1 API server on `config.bind_addr`.
///
/// Fails fast if `agent_config` / provider credentials are invalid, or if binding
/// a non-loopback address without an `auth_token`.
pub fn start_server(config: ServerConfig) -> Result<ServerHandle> {
    config.agent_config.validate()?;
    // Fail fast if remote provider credentials or URLs are invalid.
    let _ = DynamicProvider::from_config(&config.agent_config)?;

    let bind = config.bind_addr.trim();
    if bind.is_empty() {
        return Err(AgentError::Config(
            "server bind_addr must not be empty".to_string(),
        ));
    }

    let auth_token = config
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned);

    let listener = TcpListener::bind(bind).map_err(|err| {
        AgentError::Config(format!("failed to bind API server on '{bind}': {err}"))
    })?;
    let addr = listener.local_addr()?;
    let loopback_only = addr.ip().is_loopback();

    if !loopback_only && auth_token.is_none() {
        drop(listener);
        return Err(AgentError::Config(format!(
            "refusing to bind non-loopback address '{addr}' without auth_token (set LEUILD_SERVER_TOKEN or --auth-token)"
        )));
    }

    let state = Arc::new(SharedState {
        auth_token,
        loopback_only,
        agent_config: config.agent_config,
        in_flight: AtomicUsize::new(0),
    });
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_flag = Arc::clone(&shutdown);

    let handle = thread::Builder::new()
        .name("leuild-api-server".to_string())
        .spawn(move || {
            for incoming in listener.incoming() {
                if shutdown_flag.load(Ordering::Acquire) {
                    break;
                }
                match incoming {
                    Ok(stream) => {
                        if shutdown_flag.load(Ordering::Acquire) {
                            break;
                        }
                        let current = state.in_flight.fetch_add(1, Ordering::AcqRel);
                        if current >= MAX_CONCURRENT_REQUESTS {
                            state.in_flight.fetch_sub(1, Ordering::AcqRel);
                            let mut s = stream;
                            let _ = s.set_write_timeout(Some(BUSY_WRITE_TIMEOUT));
                            let _ = s.set_nonblocking(true);
                            let _ = write_http_response(
                                &mut s,
                                &HttpResponse::error(
                                    503,
                                    "Service Unavailable",
                                    "server busy: too many concurrent requests",
                                ),
                            );
                            continue;
                        }

                        let conn_state = Arc::clone(&state);
                        let spawn_res = thread::Builder::new()
                            .name("leuild-api-conn".to_string())
                            .spawn(move || {
                                struct Guard(Arc<SharedState>);
                                impl Drop for Guard {
                                    fn drop(&mut self) {
                                        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
                                    }
                                }
                                let _guard = Guard(Arc::clone(&conn_state));
                                handle_connection(stream, &conn_state);
                            });

                        if spawn_res.is_err() {
                            state.in_flight.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    Err(_) => {
                        if shutdown_flag.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|err| AgentError::Config(format!("failed to spawn server thread: {err}")))?;

    Ok(ServerHandle {
        addr,
        shutdown,
        listener_thread: Some(handle),
    })
}

fn handle_connection(mut stream: TcpStream, state: &SharedState) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let response = match read_http_request(&mut stream) {
        Ok(Some(req)) => route_request(&req, state),
        Ok(None) => return,
        Err(resp) => resp,
    };

    let _ = write_http_response(&mut stream, &response);
}

fn read_http_request(
    stream: &mut TcpStream,
) -> std::result::Result<Option<HttpRequest>, HttpResponse> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut raw = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let header_end;

    loop {
        if Instant::now() >= deadline {
            return Err(HttpResponse::error(
                408,
                "Request Timeout",
                "timed out reading HTTP headers",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _ = stream.set_read_timeout(Some(remaining.max(Duration::from_millis(50))));

        let max_to_read = (MAX_HEADER_BYTES + 1).saturating_sub(raw.len()).min(chunk.len());
        if max_to_read == 0 {
            return Err(HttpResponse::error(
                431,
                "Request Header Fields Too Large",
                "HTTP headers exceed 16 KiB limit",
            ));
        }

        let n = match stream.read(&mut chunk[..max_to_read]) {
            Ok(0) => {
                if raw.is_empty() {
                    return Ok(None);
                }
                return Err(HttpResponse::error(
                    400,
                    "Bad Request",
                    "incomplete HTTP request headers",
                ));
            }
            Ok(n) => n,
            Err(err) => {
                return Err(HttpResponse::error(
                    400,
                    "Bad Request",
                    format!("failed to read HTTP request: {err}"),
                ));
            }
        };

        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&raw) {
            if pos > MAX_HEADER_BYTES {
                return Err(HttpResponse::error(
                    431,
                    "Request Header Fields Too Large",
                    "HTTP headers exceed 16 KiB limit",
                ));
            }
            header_end = pos;
            break;
        }
        if raw.len() > MAX_HEADER_BYTES {
            return Err(HttpResponse::error(
                431,
                "Request Header Fields Too Large",
                "HTTP headers exceed 16 KiB limit",
            ));
        }
    }

    let head_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        HttpResponse::error(400, "Bad Request", "HTTP headers must be valid UTF-8")
    })?;

    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Err(HttpResponse::error(
            400,
            "Bad Request",
            "missing HTTP request line",
        ));
    };

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err(HttpResponse::error(
            400,
            "Bad Request",
            "malformed HTTP request line",
        ));
    };
    let Some(target) = parts.next() else {
        return Err(HttpResponse::error(
            400,
            "Bad Request",
            "missing request target",
        ));
    };
    let Some(version) = parts.next() else {
        return Err(HttpResponse::error(
            400,
            "Bad Request",
            "missing HTTP version",
        ));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpResponse::error(
            505,
            "HTTP Version Not Supported",
            format!("unsupported HTTP version '{version}'"),
        ));
    }

    let path = target.split('?').next().unwrap_or(target).to_string();
    let mut headers = BTreeMap::new();
    let mut content_length: Option<usize> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpResponse::error(
                400,
                "Bad Request",
                "malformed HTTP header line",
            ));
        };
        let key = name.trim().to_ascii_lowercase();
        let val = value.trim().to_string();

        if key == "content-length" {
            let parsed = val.parse::<usize>().map_err(|_| {
                HttpResponse::error(400, "Bad Request", "invalid Content-Length header")
            })?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpResponse::error(
                    400,
                    "Bad Request",
                    "conflicting Content-Length headers",
                ));
            }
            content_length = Some(parsed);
        }
        headers.insert(key, val);
    }

    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        return Err(HttpResponse::error(
            411,
            "Length Required",
            "chunked transfer-encoding is not supported; send Content-Length",
        ));
    }

    let expected_len = content_length.unwrap_or(0);
    if expected_len > MAX_BODY_BYTES {
        return Err(HttpResponse::error(
            413,
            "Payload Too Large",
            format!("request body exceeds {MAX_BODY_BYTES} byte limit"),
        ));
    }

    let body_start = header_end + 4;
    let already_read = &raw[body_start..];
    let mut body = Vec::with_capacity(expected_len);
    let take_initial = already_read.len().min(expected_len);
    body.extend_from_slice(&already_read[..take_initial]);

    while body.len() < expected_len {
        if Instant::now() >= deadline {
            return Err(HttpResponse::error(
                408,
                "Request Timeout",
                "timed out reading HTTP request body",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let _ = stream.set_read_timeout(Some(remaining.max(Duration::from_millis(50))));
        let need = (expected_len - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..need]) {
            Ok(0) => {
                return Err(HttpResponse::error(
                    400,
                    "Bad Request",
                    "incomplete request body",
                ));
            }
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(err) => {
                return Err(HttpResponse::error(
                    400,
                    "Bad Request",
                    format!("failed to read request body: {err}"),
                ));
            }
        }
    }

    Ok(Some(HttpRequest {
        method: method.to_ascii_uppercase(),
        path,
        headers,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn route_request(req: &HttpRequest, state: &SharedState) -> HttpResponse {
    if state.loopback_only
        && state.auth_token.is_none()
        && let Some(host) = req.headers.get("host")
        && !is_loopback_host_header(host)
    {
        return HttpResponse::error(
            403,
            "Forbidden",
            "Host header rejected (loopback requests only)",
        );
    }

    if req.path == "/health" {
        if req.method != "GET" {
            return HttpResponse::error(405, "Method Not Allowed", "use GET /health");
        }
        let registry = ToolRegistry::with_defaults();
        return HttpResponse::json(
            200,
            "OK",
            json!({
                "status": "ok",
                "service": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
                "provider": state.agent_config.protocol.as_str(),
                "model": state.agent_config.model,
                "workspace_ok": state.agent_config.workspace_root.is_dir(),
                "tools_count": registry.len(),
                "auth_required": state.auth_token.is_some(),
            }),
        );
    }

    if let Some(expected) = state.auth_token.as_deref()
        && !is_authorized(&req.headers, expected)
    {
        let mut resp = HttpResponse::error(
            401,
            "Unauthorized",
            "missing or invalid Authorization: Bearer <token>",
        );
        resp.extra_headers.push(("WWW-Authenticate", "Bearer"));
        return resp;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/tools") => {
            let registry = ToolRegistry::with_defaults();
            HttpResponse::json(200, "OK", json!({ "tools": registry.specs() }))
        }
        ("GET", "/v1/config") => HttpResponse::json(
            200,
            "OK",
            json!({
                "agent_name": state.agent_config.agent_name,
                "provider": state.agent_config.protocol.as_str(),
                "api_base_url": state.agent_config.effective_base_url(),
                "model": state.agent_config.model,
                "permission_mode": state.agent_config.permission_mode.as_str(),
                "max_steps": state.agent_config.max_steps,
                "timeout_secs": state.agent_config.timeout_secs,
                "max_tokens": state.agent_config.max_tokens,
                "api_key_configured": state.agent_config.has_api_key(),
                "workspace_ok": state.agent_config.workspace_root.is_dir(),
            }),
        ),
        ("POST", "/run") => {
            if !is_json_content_type(&req.headers) {
                return HttpResponse::error(
                    415,
                    "Unsupported Media Type",
                    "POST /run requires Content-Type: application/json",
                );
            }
            handle_run(&req.body, &state.agent_config, state.auth_token.is_some())
        }
        (_, "/tools" | "/v1/config" | "/run") => {
            HttpResponse::error(405, "Method Not Allowed", "HTTP method not allowed for route")
        }
        _ => HttpResponse::error(
            404,
            "Not Found",
            format!(
                "unknown route '{}'; available: GET /health, GET /tools, GET /v1/config, POST /run",
                req.path
            ),
        ),
    }
}

fn handle_run(body: &[u8], base_config: &AgentConfig, has_auth_token: bool) -> HttpResponse {
    let parsed: RunRequestBody = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(err) => {
            return HttpResponse::error(400, "Bad Request", format!("invalid JSON body: {err}"));
        }
    };

    let task = parsed.task.trim();
    if task.is_empty() {
        return HttpResponse::error(400, "Bad Request", "`task` must not be empty");
    }

    let mut effective = base_config.clone();
    if !has_auth_token {
        effective.permission_mode = PermissionMode::ReadOnly;
    }
    if let Some(limit) = parsed.max_steps {
        if limit == 0 || limit > MAX_ALLOWED_STEPS {
            return HttpResponse::error(
                400,
                "Bad Request",
                format!("`max_steps` must be between 1 and {MAX_ALLOWED_STEPS}"),
            );
        }
        effective.max_steps = limit;
    }
    if let Some(model) = parsed.model {
        if let Err(err) = validate_model_name(&model, effective.protocol) {
            return HttpResponse::error(400, "Bad Request", err.to_string());
        }
        effective.model = model.trim().to_string();
    }

    let provider = match DynamicProvider::from_config(&effective) {
        Ok(p) => p,
        Err(err) => return map_agent_error(err),
    };
    let provider_name = effective.protocol.as_str().to_string();
    let model_name = effective.model.clone();

    let agent = match Agent::new(effective, provider, ToolRegistry::with_defaults()) {
        Ok(a) => a,
        Err(err) => return map_agent_error(err),
    };

    match agent.run(task) {
        Ok(report) => HttpResponse::json(
            200,
            "OK",
            serde_json::to_value(RunResponseBody {
                ok: true,
                provider: provider_name,
                model: model_name,
                final_answer: report.final_answer,
                steps: report.steps,
            })
            .unwrap_or_else(|_| json!({"ok": true})),
        ),
        Err(err) => map_agent_error(err),
    }
}

fn map_agent_error(err: AgentError) -> HttpResponse {
    match err {
        AgentError::InvalidInput(_) | AgentError::Config(_) => {
            HttpResponse::error(400, "Bad Request", err.to_string())
        }
        AgentError::Provider(_) => HttpResponse::error(502, "Bad Gateway", err.to_string()),
        AgentError::ToolNotFound(_)
        | AgentError::ToolExecution { .. }
        | AgentError::MaxStepsExceeded(_)
        | AgentError::Cancelled => {
            HttpResponse::error(422, "Unprocessable Entity", err.to_string())
        }
        AgentError::Io(_) => HttpResponse::error(500, "Internal Server Error", err.to_string()),
    }
}

fn is_json_content_type(headers: &BTreeMap<String, String>) -> bool {
    headers
        .get("content-type")
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
        .unwrap_or(false)
}

fn is_loopback_host_header(raw_host: &str) -> bool {
    let trimmed = raw_host.trim().to_ascii_lowercase();
    let host = if trimmed.starts_with('[') {
        trimmed
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        trimmed.split(':').next().unwrap_or("").to_string()
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

fn is_authorized(headers: &BTreeMap<String, String>, expected_token: &str) -> bool {
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
    let Some((scheme, rest)) = auth.trim().split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    constant_time_eq(rest.trim().as_bytes(), expected_token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let body_bytes = serde_json::to_vec(&resp.body).unwrap_or_else(|_| b"{}".to_vec());
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.reason,
        body_bytes.len()
    );
    for (k, v) in &resp.extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes())?;
    stream.write_all(&body_bytes)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_config_redacts_auth_token_in_debug() {
        let cfg = ServerConfig {
            auth_token: Some("super-secret-token".to_string()),
            ..ServerConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-token"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn refuses_non_loopback_bind_without_auth_token() {
        let res = start_server(ServerConfig {
            bind_addr: "0.0.0.0:0".to_string(),
            auth_token: None,
            ..ServerConfig::default()
        });
        assert!(matches!(res, Err(AgentError::Config(msg)) if msg.contains("non-loopback")));
    }

    #[test]
    fn validates_bearer_scheme_case_insensitively_and_loopback_hosts() {
        let mut headers = BTreeMap::new();
        headers.insert("authorization".to_string(), "BEARER tok123".to_string());
        assert!(is_authorized(&headers, "tok123"));
        assert!(!is_authorized(&headers, "wrong"));

        assert!(is_loopback_host_header("127.0.0.1:8787"));
        assert!(is_loopback_host_header("localhost:8787"));
        assert!(is_loopback_host_header("[::1]:8787"));
        assert!(!is_loopback_host_header("evil.example:8787"));
    }
}

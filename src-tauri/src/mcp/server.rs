// HTTP server lifecycle: spawn/start/stop, bearer-token auth middleware,
// status + the settings commands. Split out of the former single-file mcp.rs.

use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::storage::{config::McpServerSettings, SettingsState};

use super::tools::BrowserMcp;

/// Last failure from starting the server (bind error, bad host, …). The task
/// only logged it, so the settings page showed "not running" with no reason;
/// `get_mcp_server_status` now reports it.
static LAST_START_ERROR: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

/// The local MCP server endpoint (for display / Claude Desktop config).
pub fn mcp_url(host: &str, port: u16) -> String {
    format!("http://{}:{}/mcp", host, port)
}

/// Spawn the MCP HTTP server on the configured host:port, if enabled in
/// settings. Called from Tauri setup (after `init_settings`). Bind failures
/// are only logged here — interactive feedback goes through `apply_mcp_server`.
pub fn spawn_mcp_server(app: AppHandle) {
    let mut cfg = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or_default();
    if !cfg.enabled {
        log::info!("MCP server disabled by settings");
        return;
    }
    // Enabled without a usable token (empty, too short, or non-ASCII from a
    // hand-edited/legacy config): auto-generate and persist a strong one, same
    // as apply_mcp_server. Previously only `is_empty()` was handled, so a short
    // legacy token went live below MIN_MCP_TOKEN_LEN.
    if cfg.api_key.len() < crate::storage::MIN_MCP_TOKEN_LEN
        || !cfg.api_key.chars().all(|c| c.is_ascii_graphic())
    {
        cfg.api_key = generate_token();
        if let Err(e) = crate::storage::set_mcp_server_settings(&app, cfg.clone()) {
            log::warn!("MCP server: failed to persist auto-generated token: {}", e);
        }
    }
    tauri::async_runtime::spawn(async move {
        let server_state = app.try_state::<McpServerState>();
        let _life_guard = match server_state.as_ref() {
            Some(s) => Some(s.lifecycle_lock.lock().await),
            None => None,
        };
        // Re-read live settings after acquiring the lifecycle lock: an apply
        // that won the lock while startup waited already applied its config.
        let live_cfg = app
            .try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.clone())
            .unwrap_or(cfg);
        if !live_cfg.enabled || running_flag(&app) {
            return;
        }
        match start_server(app.clone(), live_cfg).await {
            Ok(_) => *LAST_START_ERROR.lock() = None,
            Err(e) => {
                log::error!("MCP server failed to start: {}", e);
                *LAST_START_ERROR.lock() = Some(e);
            }
        }
    });
}

/// The static tool list, reported to the UI (and implicitly what a client
/// gets from `tools/list`). DERIVED from the agent tool registry: every
/// catalog tool that declares an MCP counterpart, plus the MCP-only extras —
/// adding a tool with an `mcp` mapping there updates this list automatically.
/// The router test in `tools.rs` locks this list against the actually
/// registered `#[tool]` methods, so the two can no longer drift.
pub fn tool_names() -> Vec<&'static str> {
    crate::agent::tools::registry::mcp_names()
}

/// The tools currently exposed to clients: `exposed_tools` filters
/// `tool_names()` (empty list = everything, the backward-compatible default).
pub fn effective_tool_names(exposed: &[String]) -> Vec<String> {
    let all = tool_names();
    if exposed.is_empty() {
        return all.iter().map(|s| s.to_string()).collect();
    }
    let set: std::collections::HashSet<&str> = exposed.iter().map(|s| s.as_str()).collect();
    all.iter()
        .filter(|n| set.contains(**n))
        .map(|s| s.to_string())
        .collect()
}

/// Current local MCP server status, returned to the settings UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub running: bool,
    pub url: String,
    /// Whether an auto-generated bearer token exists.
    pub has_token: bool,
    /// The bearer token itself. Returned in plaintext: the settings UI shows
    /// it so it can be copied into the client config (it is already visible
    /// inside `config_json`).
    pub token: String,
    /// Ready-to-paste client config JSON (URL + Authorization header).
    pub config_json: Option<String>,
    pub error: Option<String>,
    /// The tools actually exposed under the current `exposed_tools` config
    /// (local file tools are excluded outside local mode).
    pub tools: Vec<String>,
    /// The full tool catalog (for the settings UI's exposure checklist).
    pub all_tools: Vec<String>,
    /// Whether the server is bound to loopback ("本地模式") — the only mode
    /// where file transfer tools are offered.
    pub local_mode: bool,
}

impl McpServerStatus {
    fn from_cfg(cfg: &McpServerSettings, running: bool, error: Option<String>) -> Self {
        let local_mode = is_loopback_host(&cfg.host);
        let mut tools = effective_tool_names(&cfg.exposed_tools);
        if !local_mode {
            tools.retain(|t| !super::tools::is_local_file_tool(t));
        }
        Self {
            enabled: cfg.enabled,
            host: cfg.host.clone(),
            port: cfg.port,
            running,
            url: mcp_url(&cfg.host, cfg.port),
            has_token: !cfg.api_key.is_empty(),
            token: cfg.api_key.clone(),
            config_json: (cfg.enabled && !cfg.api_key.is_empty())
                .then(|| client_config_json(&cfg.host, cfg.port, &cfg.api_key)),
            error,
            tools,
            all_tools: tool_names().iter().map(|s| s.to_string()).collect(),
            local_mode,
        }
    }
}

/// Generate a fresh random bearer token (uuid v4 ×2, hex, no dashes).
fn generate_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Build the client config JSON for Claude Desktop / Cursor: a ready-to-paste
/// `mcpServers` block with the endpoint URL and the bearer-token header.
fn client_config_json(host: &str, port: u16, token: &str) -> String {
    let cfg = serde_json::json!({
        "mcpServers": {
            "x-browser": {
                "url": mcp_url(host, port),
                "headers": { "Authorization": format!("Bearer {}", token) },
            }
        }
    });
    serde_json::to_string_pretty(&cfg).unwrap_or_default()
}

/// Per-listener cancellation handle (R-015).
///
/// Wraps a `tokio::sync::watch` flag driving both `axum::serve`'s graceful
/// shutdown future and `BrowserMcp::call_tool`'s cancellation `select!` branch,
/// plus a hook that cancels rmcp's
/// `StreamableHttpServerConfig.cancellation_token` (closing rmcp SSE streams
/// and stopping new request dispatch).
///
/// Note on types: `tokio-util` is a transitive dependency only (absent from
/// `Cargo.toml` and not re-exported by rmcp 3.1), so we never name
/// `tokio_util::...` in type positions. We get `config.cancellation_token` via
/// type inference on the public field and capture a clone in a closure.
#[derive(Clone)]
pub struct ListenerCancellation {
    tx: tokio::sync::watch::Sender<bool>,
    on_cancel: std::sync::Arc<dyn Fn() + Send + Sync>,
}

impl Default for ListenerCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl ListenerCancellation {
    pub fn new() -> Self {
        Self::with_cancel_hook(|| {})
    }

    pub fn with_cancel_hook<F>(hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Self {
            tx,
            on_cancel: std::sync::Arc::new(hook),
        }
    }

    pub fn cancel(&self) {
        // `send_replace` updates state even with zero current receivers.
        let _ = self.tx.send_replace(true);
        (self.on_cancel)();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        // If all senders are dropped (router/state torn down), Err also means closed.
        let _ = rx.changed().await;
    }
}

/// Handle to the `LocalSessionManager` of one listener so `stop_listener` can
/// close every active session explicitly (closing `SessionEvent::Close` on each
/// session worker) instead of leaving idle sessions alive until the 24h
/// keep-alive timeout.
#[derive(Clone)]
pub struct ListenerSessions {
    manager: std::sync::Arc<LocalSessionManager>,
}

impl ListenerSessions {
    pub async fn close_all(&self) {
        use rmcp::transport::streamable_http_server::session::SessionManager;
        // Snapshot IDs and DROP the read guard BEFORE `close_session` (which
        // acquires `sessions.write()`) — otherwise read→write self-deadlock.
        let ids: Vec<_> = {
            let guard = self.manager.sessions.read().await;
            guard.keys().cloned().collect()
        };
        for id in ids {
            // `LocalSessionHandle::close` enqueues `SessionEvent::Close` (it
            // does not wait on worker exit), so this loop is quick.
            let _ = self.manager.close_session(&id).await;
        }
    }
}

/// Tracks the running MCP server task so it can be stopped/restarted on demand.
pub struct McpServerState {
    pub handle: parking_lot::Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    /// Cancellation token for the currently running listener (independent per
    /// `start_server` generation). Taken and cancelled by `stop_listener`.
    pub cancellation: parking_lot::Mutex<Option<ListenerCancellation>>,
    /// Session registry of the currently running listener (paired with
    /// `cancellation` on `start_server` / `stop_listener`).
    pub sessions: parking_lot::Mutex<Option<ListenerSessions>>,
    /// Closes rmcp transport streams AFTER handlers have had a chance to send
    /// their cancellation response (otherwise client calls can hang on EOF).
    transport_close: parking_lot::Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    /// Set while the serve loop is alive; the spawned task clears it when it
    /// exits (bind/serve error), so status can tell "running" from a leftover
    /// handle without `JoinHandle::is_finished` (not exposed by
    /// `tauri::async_runtime`).
    pub alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic listener generation, bumped by each new `start_server` (and
    /// read on `stop_listener`). A serve task only clears `alive` on exit if
    /// `server_gen` still equals its own generation, so an old task exiting
    /// after a new server started can never clobber the new `alive = true`.
    pub server_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Global listener lifecycle mutex (async — held across `.await`s).
    /// Serializes `apply_mcp_server_inner` (direct, `apply_if_changed`, and
    /// their internal rollback/recovery) and startup `spawn_mcp_server`.
    /// Non-reentrant: `start_server` and `stop_listener` never lock it.
    pub lifecycle_lock: tokio::sync::Mutex<()>,
}

impl Default for McpServerState {
    fn default() -> Self {
        Self::new()
    }
}

impl McpServerState {
    pub fn new() -> Self {
        Self {
            handle: parking_lot::Mutex::new(None),
            cancellation: parking_lot::Mutex::new(None),
            sessions: parking_lot::Mutex::new(None),
            transport_close: parking_lot::Mutex::new(None),
            alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            server_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            lifecycle_lock: tokio::sync::Mutex::new(()),
        }
    }
}

/// Clear `alive` only when `current_gen` has not advanced past `my_gen`.
fn clear_alive_if_current(
    alive: &std::sync::atomic::AtomicBool,
    current_gen: &std::sync::atomic::AtomicU64,
    my_gen: u64,
) {
    if current_gen.load(std::sync::atomic::Ordering::SeqCst) == my_gen {
        alive.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Failed-auth throttle, keyed by client address: `(failures, last failure)`.
/// The token is compared in constant time, but nothing else stopped an attacker
/// from trying millions of them — this endpoint can execute arbitrary JS in
/// tabs and inject OS-level keystrokes. After a few wrong attempts the client
/// has to wait (doubling, capped at 60s) before the next one; a successful auth
/// clears its entry.
static AUTH_FAILURES: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Wrong attempts a client may make before the backoff starts (a stale client
/// config is a common, harmless cause).
const AUTH_FREE_ATTEMPTS: u32 = 5;
/// Cap on tracked clients — when full, stale entries are dropped and the oldest
/// half evicted rather than wiping active offenders wholesale.
const AUTH_FAILURE_TRACK_MAX: usize = 256;
/// How long an idle failure entry is kept before being forgotten (15 minutes).
const AUTH_FAILURE_RETAIN: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Throttle key for a source IP: IPv4 (and IPv4-mapped IPv6) by exact address,
/// IPv6 by `/64` prefix so rotating interface addresses within one allocation
/// does not mint unlimited fresh 5-attempt budgets.
fn auth_client_key(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// Drop expired throttle entries, and if still at/over `AUTH_FAILURE_TRACK_MAX`
/// evict the oldest half by last failure time — never `clear()` the whole table
/// (an IP spray must not erase active offenders' lockouts).
fn prune_auth_failures(
    map: &mut std::collections::HashMap<String, (u32, std::time::Instant)>,
    now: std::time::Instant,
) {
    map.retain(|_, (_, last)| now.saturating_duration_since(*last) < AUTH_FAILURE_RETAIN);
    if map.len() < AUTH_FAILURE_TRACK_MAX {
        return;
    }
    let mut by_age: Vec<(String, std::time::Instant)> = map
        .iter()
        .map(|(k, (_, last))| (k.clone(), *last))
        .collect();
    by_age.sort_by_key(|(_, last)| *last);
    let evict = by_age.len().div_ceil(2);
    for (k, _) in by_age.into_iter().take(evict.max(1)) {
        map.remove(&k);
    }
}

/// How long a client with `failures` wrong attempts must wait before the next
/// one: free for the first [`AUTH_FREE_ATTEMPTS`], then 1s, 2s, 4s … capped at
/// 60s.
fn auth_backoff(failures: u32) -> std::time::Duration {
    if failures < AUTH_FREE_ATTEMPTS {
        return std::time::Duration::ZERO;
    }
    let shift = (failures - AUTH_FREE_ATTEMPTS).min(6);
    std::time::Duration::from_secs((1u64 << shift).min(60))
}

/// Bearer-token check for the MCP endpoint. Reads the current token from
/// settings on every request, so a token change takes effect on restart
/// (the whole server is restarted by `apply_mcp_server` anyway).
async fn auth_middleware(
    axum::extract::State(app): axum::extract::State<AppHandle>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    // Origin / DNS-rebinding defense in depth (R-053). `disable_allowed_hosts`
    // stays on below so LAN IP and machine-name Host headers keep working;
    // browsers still enforce `Origin` on cross-origin requests, so validating
    // Origin here blocks cross-site browser calls to a rebound LAN/loopback IP.
    if let Some(origin_val) = req.headers().get(axum::http::header::ORIGIN) {
        let Ok(origin) = origin_val.to_str() else {
            return (StatusCode::FORBIDDEN, "forbidden: invalid Origin header").into_response();
        };
        let host_header = req
            .headers()
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok());
        if !origin_allowed(origin, host_header) {
            return (StatusCode::FORBIDDEN, "forbidden: Origin not allowed").into_response();
        }
    }

    // Disabled servers must reject requests immediately, even on a listener
    // that has not finished stopping (R-049 config/stop race window).
    let (enabled, token) = app
        .try_state::<SettingsState>()
        .map(|s| {
            let g = s.0.lock();
            (g.mcp_server.enabled, g.mcp_server.api_key.clone())
        })
        .unwrap_or((false, String::new()));
    if !enabled {
        return (StatusCode::SERVICE_UNAVAILABLE, "mcp server is disabled").into_response();
    }

    let source_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip());
    let client = source_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    // Throttle map key aggregates IPv6 by /64 while `client` (audit source)
    // stays a parseable IP address.
    let auth_key = source_ip
        .map(auth_client_key)
        .unwrap_or_else(|| "unknown".to_string());
    // Compute lockout state but STILL compare the token: a client presenting
    // the CORRECT token must never be locked out by unrelated failed attempts
    // (on loopback every local client shares the 127.0.0.1 key, so one bad
    // local process could otherwise keep every legitimate client at 429).
    let locked = {
        let map = AUTH_FAILURES.lock();
        map.get(&auth_key)
            .map(|(failures, last)| {
                let wait = auth_backoff(*failures);
                !wait.is_zero() && last.elapsed() < wait
            })
            .unwrap_or(false)
    };
    if token.is_empty() {
        // Enabled servers always get a token generated at apply/spawn time —
        // if the stored token is somehow empty anyway, deny rather than serve
        // an unauthenticated remote browser-control endpoint (its tools can
        // execute arbitrary JS / send OS-level keys).
        // Security audit records ONLY the source IP and fixed reason — never
        // the Authorization header, token or request body.
        super::audit::record_auth_failure(
            &app,
            super::audit::SecurityEventKind::AuthFailed,
            &client,
        );
        return (
            StatusCode::UNAUTHORIZED,
            "unauthorized: server has no token configured",
        )
            .into_response();
    }
    let valid = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| constant_time_bearer_eq(v, &token))
        .unwrap_or(false);
    if valid {
        AUTH_FAILURES.lock().remove(&auth_key);
        next.run(req).await
    } else {
        if locked {
            super::audit::record_auth_failure(
                &app,
                super::audit::SecurityEventKind::RateLimited,
                &client,
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed authentication attempts — retry later",
            )
                .into_response();
        }
        {
            let mut map = AUTH_FAILURES.lock();
            prune_auth_failures(&mut map, std::time::Instant::now());
            let entry = map
                .entry(auth_key)
                .or_insert((0, std::time::Instant::now()));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = std::time::Instant::now();
        }
        super::audit::record_auth_failure(
            &app,
            super::audit::SecurityEventKind::AuthFailed,
            &client,
        );
        (
            StatusCode::UNAUTHORIZED,
            "unauthorized: missing or invalid bearer token",
        )
            .into_response()
    }
}

/// Constant-time `Bearer <token>` comparison. This endpoint can execute
/// arbitrary JS and inject OS-level keystrokes — a plain `==` on the header
/// is a timing side channel that can help an attacker recover the token byte
/// by byte (LAN attacker model). The token's LENGTH is not treated as secret
/// (it leaks via the early length check), but every byte position is always
/// XORed regardless of where a mismatch occurred, so no per-byte timing
/// signal survives.
fn constant_time_bearer_eq(header: &str, token: &str) -> bool {
    // RFC 7235: the auth SCHEME is case-insensitive. Comparing the whole header
    // against a literal "Bearer …" rejected a client sending `bearer …` /
    // `BEARER …` — and every such 401 counted toward the per-IP lockout, so a
    // perfectly valid client could lock itself out completely.
    let Some((scheme, rest)) = header.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    // RFC 7235 allows one or more spaces between the scheme and credentials;
    // HTTP parsers already strip trailing OWS, so only leading spaces remain.
    let rest = rest.trim_start_matches(' ');
    let (a, b) = (rest.as_bytes(), token.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Whether a configured bind host is loopback-only ("本地模式"): localhost,
/// 127.0.0.0/8 or ::1. File transfer tools (upload/download/list_downloads)
/// touch the local disk and are only offered in this mode.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    // Strip the brackets `normalize_mcp_server` adds around IPv6 literals so
    // both raw ("::1", "0:0:0:0:0:0:0:1") and stored ("[::1]", "[0:0:0:0:0:0:0:1]")
    // spellings are judged by their parsed address, not string equality.
    let bare = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(h);
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|m| m.is_loopback())
        }
        Err(_) => false,
    }
}

/// Split a `Host` header value into `(lowercase host without brackets, port)`.
/// Rejects authorities containing path/userinfo/whitespace or malformed ports.
fn split_host_header(value: &str) -> Option<(String, Option<u16>)> {
    let h = value.trim();
    if h.is_empty()
        || h.contains(['/', '\\', '@'])
        || h.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    if let Some(rest) = h.strip_prefix('[') {
        let (v6, after) = rest.split_once(']')?;
        let host: std::net::Ipv6Addr = v6.parse().ok()?;
        let port = if after.is_empty() {
            None
        } else {
            let p = after.strip_prefix(':')?;
            if p.is_empty() {
                return None;
            }
            Some(p.parse::<u16>().ok()?)
        };
        Some((host.to_string(), port))
    } else if let Some((host, p)) = h.rsplit_once(':') {
        if host.contains(':') || p.is_empty() {
            return None; // unbracketed IPv6-with-port is invalid Host syntax
        }
        Some((host.to_ascii_lowercase(), Some(p.parse::<u16>().ok()?)))
    } else {
        Some((h.to_ascii_lowercase(), None))
    }
}

/// Pure Origin-vs-Host policy for the MCP endpoint (R-053):
/// - Empty/missing Origin -> `true` (native MCP clients such as Claude Desktop,
///   Cursor and `reqwest` send no `Origin`; `auth_middleware` skips the call
///   entirely when the header is absent).
/// - `"null"` (opaque / sandboxed iframe / local file origins), malformed URLs
///   and non-http(s) schemes -> `false`.
/// - Loopback origins (`localhost`, `127.0.0.0/8`, `::1`, IPv4-mapped loopback)
///   -> `true` regardless of port: loopback origins cannot originate from a
///   remote domain's DNS rebinding, and local dev UIs on another loopback port
///   remain usable. (Policy decision: localhost with a different port is
///   allowed; `Origin: null` is NOT.)
/// - Any other (LAN / domain) origin -> allowed ONLY when its host matches the
///   request `Host` header's host (case-insensitive; IP literals compared by
///   parsed address) AND its effective port (`port_or_known_default`) matches
///   the `Host` port (defaulting to 80 for this plain-HTTP server when `Host`
///   carries no port). Thus `Origin: http://evil.example` hitting a rebound
///   `Host: 192.168.1.20:16699` is rejected while same-origin LAN pages pass.
fn origin_allowed(origin: &str, host_header: Option<&str>) -> bool {
    let o = origin.trim();
    if o.is_empty() {
        return true;
    }
    if o.eq_ignore_ascii_case("null") {
        return false;
    }
    let Ok(u) = url::Url::parse(o) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    // `Url::host_str()` keeps IPv6 brackets ("[fd00::1]") while
    // `split_host_header` returns bare IPv6 ("fd00::1"); using typed `u.host()`
    // and normalizing both sides through `parse_ip_literal` avoids comparing
    // mismatched bracket spellings as strings.
    let origin_host = match u.host() {
        Some(url::Host::Ipv6(v6)) => v6.to_string(),
        Some(url::Host::Ipv4(v4)) => v4.to_string(),
        Some(url::Host::Domain(d)) if !d.is_empty() => d.to_string(),
        _ => return false,
    };
    if is_loopback_host(&origin_host) {
        return true;
    }
    let Some(h_raw) = host_header else {
        return false;
    };
    let Some((h_host, h_port)) = split_host_header(h_raw) else {
        return false;
    };
    let hosts_match = match (parse_ip_literal(&h_host), parse_ip_literal(&origin_host)) {
        (Some(a), Some(b)) => a == b,
        _ => h_host.trim_end_matches('.') == origin_host.trim_end_matches('.'),
    };
    if !hosts_match {
        return false;
    }
    let origin_port = u.port_or_known_default();
    origin_port == Some(h_port.unwrap_or(80))
}

/// Parse an IP literal after stripping at most one surrounding `[...]` pair.
fn parse_ip_literal(s: &str) -> Option<std::net::IpAddr> {
    let bare = s
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(s);
    bare.parse::<std::net::IpAddr>().ok()
}

/// Build the axum `/mcp` router with Bearer `auth_middleware` (shared by the
/// production listener and the real HTTP transport tests, so tests exercise
/// the exact production router without constructing a window or EventLoop).
#[cfg(test)]
fn mcp_router(app: AppHandle, local_mode: bool) -> axum::Router {
    // rmcp 默认只放行 loopback Host（防 DNS rebinding），局域网 IP / 机器名 的
    // 请求会被 403 "Host header is not allowed"。局域网访问是本产品的受支持
    // 场景（Bearer Token 认证 + auth_middleware 的 Origin 纵深防护），因此
    // 保留关闭 Host 过滤。
    let config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    let listener_cancel = ListenerCancellation::new();
    let session_manager = default_session_manager();
    mcp_router_with_runtime(app, local_mode, config, session_manager, listener_cancel)
}

fn default_session_manager() -> std::sync::Arc<LocalSessionManager> {
    // rmcp 默认 5 分钟无 JSON-RPC 消息即关闭会话（挂着的长连接不算活动），
    // 客户端若不按规范在 404 后重新 initialize，之后每次调用都会持续报
    // "Session not found"。本地桌面场景下两次工具调用间空闲超过 5 分钟
    // 很常见，因此放宽到 24 小时（而不是永久）：客户端崩溃/不发 DELETE
    // 就重连时，僵尸会话最终会被回收，而不是无上限累积 task 与 map 项。
    let mut session_manager = LocalSessionManager::default();
    session_manager.session_config.keep_alive = Some(std::time::Duration::from_secs(24 * 60 * 60));
    std::sync::Arc::new(session_manager)
}

fn mcp_router_with_runtime(
    app: AppHandle,
    local_mode: bool,
    config: StreamableHttpServerConfig,
    session_manager: std::sync::Arc<LocalSessionManager>,
    listener_cancel: ListenerCancellation,
) -> axum::Router {
    let factory_app = app.clone();
    let factory_cancel = listener_cancel.clone();
    let service = StreamableHttpService::new(
        move || {
            Ok(BrowserMcp::new(
                factory_app.clone(),
                local_mode,
                factory_cancel.clone(),
            ))
        },
        session_manager,
        config,
    );
    axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn_with_state(app, auth_middleware))
}

/// Bind the listener and serve the MCP endpoint on the given port. Stores the
/// task handle and listener cancellation token in `McpServerState` so
/// `stop_listener` / `apply_mcp_server` can stop it (and its sessions) later.
async fn start_server(app: AppHandle, cfg: McpServerSettings) -> Result<McpServerStatus, String> {
    let bind = format!("{}:{}", cfg.host, cfg.port);
    // The endpoint can execute arbitrary JS in tabs and inject OS-level keys —
    // binding beyond loopback exposes it to the LAN. Warn loudly (don't
    // refuse: an explicit 0.0.0.0 with a token is a legitimate LAN setup).
    if !is_loopback_host(&cfg.host) {
        log::warn!(
            "MCP server bound to non-loopback address {} — the browser-control endpoint is \
             reachable from the network; ensure the token is set and the port is firewalled",
            bind
        );
    }
    // Bind BEFORE mutating shared state: a failed bind leaves any still-running
    // listener's handle/alive intact, and a listener already stopped by
    // `stop_listener` is already `alive = false`.
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("无法监听 {}: {}", bind, e))?;
    log::info!("MCP server listening on {}/mcp", bind);

    // `StreamableHttpServerConfig::default()` creates a FRESH `CancellationToken`
    // per call; cloning the handle shares the same underlying token state. Link
    // our `ListenerCancellation` hook to it so `cancel()` fires rmcp's token
    // (closing SSE streams) AND our watch flag (dropping `call_tool` futures).
    let http_config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    let rmcp_ct = http_config.cancellation_token.clone();
    // Tool futures are cancelled by our watch token first so their error
    // responses can flush; rmcp's transport token is closed only after the
    // bounded graceful drain (or immediately on teardown fallback).
    let listener_cancel = ListenerCancellation::new();
    let transport_close_cb: std::sync::Arc<dyn Fn() + Send + Sync> =
        std::sync::Arc::new(move || rmcp_ct.cancel());
    let local_mode = is_loopback_host(&cfg.host);
    let session_manager = default_session_manager();
    let listener_sessions = ListenerSessions {
        manager: session_manager.clone(),
    };
    let router = mcp_router_with_runtime(
        app.clone(),
        local_mode,
        http_config,
        session_manager,
        listener_cancel.clone(),
    );

    // Allocate this server's generation BEFORE spawning; the task clears
    // `alive` on exit ONLY if `server_gen` is still its own generation.
    let state = app.try_state::<McpServerState>();
    let alive = state
        .as_ref()
        .map(|s| s.alive.clone())
        .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let current_gen = state
        .as_ref()
        .map(|s| s.server_gen.clone())
        .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let my_gen = current_gen
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .wrapping_add(1);
    alive.store(true, std::sync::atomic::Ordering::SeqCst);

    let shutdown_cancel = listener_cancel.clone();
    let task_alive = alive.clone();
    let task_gen = current_gen.clone();
    let handle = tauri::async_runtime::spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_cancel.cancelled().await;
        })
        .await
        {
            if task_gen.load(std::sync::atomic::Ordering::SeqCst) == my_gen {
                log::error!("MCP server error: {}", e);
                *LAST_START_ERROR.lock() = Some(format!("MCP server error: {}", e));
            }
        }
        clear_alive_if_current(&task_alive, &task_gen, my_gen);
    });
    if let Some(state) = state.as_ref() {
        // Short independent lock scopes (never hold two mutexes together).
        let old_handle = state.handle.lock().replace(handle);
        let old_cancel = state.cancellation.lock().replace(listener_cancel);
        let old_sessions = state.sessions.lock().replace(listener_sessions);
        let old_transport_close = state.transport_close.lock().replace(transport_close_cb);
        // Clean up any previous listener replaced by a direct `start_server`
        // call that did not go through `stop_listener`.
        if let Some(c) = old_cancel {
            c.cancel();
        }
        if let Some(close) = old_transport_close {
            close();
        }
        if let Some(s) = old_sessions {
            tauri::async_runtime::spawn(async move {
                s.close_all().await;
            });
        }
        if let Some(old) = old_handle {
            old.abort();
        }
    }
    Ok(McpServerStatus::from_cfg(&cfg, true, None))
}

/// Read-only status for the settings UI.
#[tauri::command]
pub fn get_mcp_server_status(app: AppHandle) -> McpServerStatus {
    let running = app
        .try_state::<McpServerState>()
        .map(|s| {
            // The task clears `alive` when it exits (bind/serve error), so a
            // leftover handle never reports "running forever".
            s.alive.load(std::sync::atomic::Ordering::SeqCst)
        })
        .unwrap_or(false);
    let cfg = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or_default();
    let error = if running {
        None
    } else {
        LAST_START_ERROR.lock().clone()
    };
    McpServerStatus::from_cfg(&cfg, running, error)
}

/// Whether two configs differ in a way that needs the listener restarted.
/// `exec_mode`, the per-call approve list and the audit-log settings are read
/// from settings on every request, so they are not compared; `exposed_tools`
/// is snapshotted per connection, and `exposed_skills` selection changes
/// restart too because rmcp 3.1 `notifications/prompts/list_changed` requires
/// client opt-in subscription — reconnecting refreshes `prompts/list`.
fn needs_restart(before: &McpServerSettings, after: &McpServerSettings) -> bool {
    before.enabled != after.enabled
        || before.host != after.host
        || before.port != after.port
        || before.api_key != after.api_key
        // `exposed_tools` is snapshotted per connection (`BrowserMcp::new`), so
        // unchecking a tool is the ONLY tool-level revocation there is — and it
        // used to be a no-op for every already-connected client until it
        // reconnected by itself. Restarting the listener drops those sessions.
        || before.exposed_tools != after.exposed_tools
        // Compare only the deduplicated prompt-id selection signature, not the
        // `content` snapshots: skill body text is read live on every request
        // (`prompts/get` / `load_skill`), while changing which skills are
        // exposed needs a reconnect to refresh `prompts/list` reliably.
        || super::skills::selection_key(&before.exposed_skills)
            != super::skills::selection_key(&after.exposed_skills)
}

/// Apply the persisted MCP settings when the listener-relevant part changed
/// since `before` was read. The global settings save writes `mcp_server`
/// without going through [`apply_mcp_server`], so enabling the server or
/// changing its port used to update the form while the old listener kept
/// running (status said "running" on a port nothing listens on) — and the
/// token the running server enforces is read live, so the UI's token and the
/// enforced one could differ too.
///
/// The pre-check here is only a lock-free fast path for the common no-change
/// case; the actual apply delegates to [`apply_mcp_server_inner`], which holds
/// the global `lifecycle_lock` and re-reads live `SettingsState` (`after`) and
/// `running_flag` inside the lock so queued callers serialize cleanly.
pub async fn apply_if_changed(
    app: AppHandle,
    before: McpServerSettings,
) -> Result<(), crate::error::AppError> {
    let after = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or_default();
    if !needs_restart(&before, &after) && after.enabled == running_flag(&app) {
        // Runtime-read settings (exec mode / whitelist / audit) still take
        // effect immediately without touching a healthy matching listener.
        crate::mcp::sync_settings(&app);
        return Ok(());
    }
    log::info!("MCP server settings changed via the global save — applying");
    // `save_settings_inner` has ALREADY persisted `after`; pass `before` and
    // skip re-persisting here. If the runtime switch fails, `save_settings`
    // runs the single owning compensation (rollback disk/mirror + re-apply).
    apply_mcp_server_inner(app, after, false, Some(before), production_persist())
        .await
        .map(|_| ())
}

/// Persist the local MCP server settings and apply them immediately:
/// stop the old server (if any), then start/stop per the new config.
///
/// When enabling, a bearer token is auto-generated if none exists yet
/// (`api_key` empty), or unconditionally replaced when `regenerate_token` is
/// set — the generated token is persisted so it survives restarts and the
/// client config shown in the UI keeps working. A token that is still the
/// scrubbed sentinel ("••••••") keeps the existing value.
/// Serializes the OUTERMOST local-MCP config writers (`apply_mcp_server` and
/// `save_settings`) across both persistence and runtime apply/rollback.
/// Distinct from non-reentrant `lifecycle_lock`: never acquired inside
/// `apply_mcp_server_inner` or `apply_if_changed`, which callers already hold
/// this lock to invoke. Order when also held with inner locks:
/// `mcp_config_write_lock` → `lifecycle_lock` → `STORE_WRITE_LOCK` (persist).
static MCP_CONFIG_WRITE_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

pub(crate) fn mcp_config_write_lock() -> &'static tokio::sync::Mutex<()> {
    &MCP_CONFIG_WRITE_LOCK
}

#[tauri::command]
pub async fn apply_mcp_server(
    app: AppHandle,
    settings: McpServerSettings,
    regenerate_token: bool,
) -> Result<McpServerStatus, crate::error::AppError> {
    let _cfg_guard = mcp_config_write_lock().lock().await;
    apply_mcp_server_with_before(app, settings, regenerate_token, None).await
}

/// Shared implementation of [`apply_mcp_server`]. `before_override` is supplied
/// by [`apply_if_changed`], where the settings store has already been updated
/// by the bulk save and re-reading it would lose the pre-save snapshot.
fn running_flag(app: &AppHandle) -> bool {
    app.try_state::<McpServerState>()
        .map(|s| s.alive.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(false)
}

/// Injected persistence for transactional tests. Production passes
/// `set_mcp_server_settings`; tests pass an in-memory closure so unit tests
/// NEVER touch the OS keyring's shared `mcp-server:local` account.
type PersistMcpFn =
    std::sync::Arc<dyn Fn(&AppHandle, McpServerSettings) -> Result<(), String> + Send + Sync>;

fn production_persist() -> PersistMcpFn {
    std::sync::Arc::new(crate::storage::set_mcp_server_settings)
}

async fn persist_mcp_with(
    app: &AppHandle,
    cfg: McpServerSettings,
    persist: &PersistMcpFn,
) -> Result<(), crate::error::AppError> {
    let app2 = app.clone();
    let persist2 = persist.clone();
    tauri::async_runtime::spawn_blocking(move || persist2(&app2, cfg))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

/// Stop the current listener:
/// 1. Fire `ListenerCancellation` so `BrowserMcp::call_tool` drops tool futures.
/// 2. Give `axum::serve` a bounded window to send cancellation responses and drain.
/// 3. Close rmcp transport streams and all `LocalSessionManager` sessions, aborting
///    any remaining serve task so the socket is released.
///
/// Does NOT lock `lifecycle_lock` itself (callers hold it; never re-acquire).
async fn stop_listener(app: &AppHandle) {
    let (old, gen_at_stop, cancel, sessions, transport_close) =
        match app.try_state::<McpServerState>() {
            Some(state) => {
                let old = state.handle.lock().take();
                let cancel = state.cancellation.lock().take();
                let sessions = state.sessions.lock().take();
                let transport_close = state.transport_close.lock().take();
                let g = state.server_gen.load(std::sync::atomic::Ordering::SeqCst);
                (old, Some(g), cancel, sessions, transport_close)
            }
            None => (None, None, None, None, None),
        };
    // First cancel tool futures while session workers and HTTP response streams
    // are still alive, so clients receive a cancelled result instead of hanging.
    if let Some(cancel) = &cancel {
        cancel.cancel();
    }
    if let Some(mut h) = old {
        if tokio::time::timeout(std::time::Duration::from_secs(2), &mut h)
            .await
            .is_err()
        {
            if let Some(close) = &transport_close {
                close();
            }
            h.abort();
            let _ = h.await;
        }
    }
    if let Some(close) = &transport_close {
        close();
    }
    if let Some(sessions) = sessions {
        sessions.close_all().await;
    }
    if let Some(state) = app.try_state::<McpServerState>() {
        if gen_at_stop
            .is_none_or(|g| state.server_gen.load(std::sync::atomic::Ordering::SeqCst) == g)
        {
            state
                .alive
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

async fn apply_mcp_server_with_before(
    app: AppHandle,
    settings: McpServerSettings,
    regenerate_token: bool,
    before_override: Option<McpServerSettings>,
) -> Result<McpServerStatus, crate::error::AppError> {
    apply_mcp_server_inner(
        app,
        settings,
        regenerate_token,
        before_override,
        production_persist(),
    )
    .await
}

/// Transactional runtime apply:
/// - `before_override == None` (direct `apply_mcp_server` command): this call
///   owns persistence. If switching the listener fails, BOTH the persisted
///   config (`persist` with `before`) and the previous runtime (`before`) are
///   restored before returning `Err` — so an error means "not applied".
/// - `before_override == Some` (`apply_if_changed` after `save_settings`):
///   settings are ALREADY persisted; never write them a second time. Because
///   `SettingsState` ALREADY holds the new config while an old listener may
///   still be running (possibly waiting on `lifecycle_lock` for a long time),
///   stop the old listener FIRST inside the lock when a restart is needed so
///   old sessions never execute against the new SettingsState (R-049). On
///   failure leave `alive=false` and return `Err` so `save_settings` runs its
///   single compensation rollback (disk/mirror + `apply_if_changed` old).
/// - `direct_command` persists first (so a failed persist never disturbs the
///   running listener and `needs_restart` compares normalized `after`), with
///   NO `.await` points between persist completing and `stop_listener` below.
///
/// Holds `lifecycle_lock` for the entire stop → start → rollback/compensation
/// transaction (and reads `before`/`after`/`running` after acquiring it). All
/// recovery below calls lock-free helpers (`persist_mcp_with`, `stop_listener`,
/// `start_server`) directly so nothing re-locks the non-reentrant mutex.
async fn apply_mcp_server_inner(
    app: AppHandle,
    settings: McpServerSettings,
    regenerate_token: bool,
    before_override: Option<McpServerSettings>,
    persist: PersistMcpFn,
) -> Result<McpServerStatus, crate::error::AppError> {
    let server_state = app.try_state::<McpServerState>();
    let _life_guard = match server_state.as_ref() {
        Some(s) => Some(s.lifecycle_lock.lock().await),
        None => None,
    };
    let direct_command = before_override.is_none();
    let before = before_override.unwrap_or_else(|| {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.clone())
            .unwrap_or_default()
    });
    let mut settings = settings;
    if settings.enabled && (regenerate_token || settings.api_key.is_empty()) {
        settings.api_key = generate_token();
    }

    if direct_command {
        persist_mcp_with(&app, settings.clone(), &persist).await?;
    } else if running_flag(&app) {
        let live = app
            .try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.clone())
            .unwrap_or_else(|| settings.clone());
        let running = running_flag(&app);
        if needs_restart(&before, &live) || live.enabled != running {
            // Stop old sessions/listener BEFORE reading `after` or executing
            // any other work under the already-updated SettingsState.
            stop_listener(&app).await;
        }
    }
    // Use the persisted/normalized config from SettingsState where available
    // (production setter updates it; test persist closure updates it too).
    let after = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or(settings);
    crate::mcp::sync_settings(&app);
    let running = running_flag(&app);
    if !needs_restart(&before, &after) && after.enabled == running {
        *LAST_START_ERROR.lock() = None;
        return Ok(McpServerStatus::from_cfg(&after, running, None));
    }

    stop_listener(&app).await;
    if !after.enabled {
        log::info!("MCP server stopped (disabled by settings)");
        *LAST_START_ERROR.lock() = None;
        return Ok(McpServerStatus::from_cfg(&after, false, None));
    }

    match start_server(app.clone(), after).await {
        Ok(status) => {
            *LAST_START_ERROR.lock() = None;
            Ok(status)
        }
        Err(e) => {
            *LAST_START_ERROR.lock() = Some(e.clone());
            if !direct_command {
                // Bulk save owns disk/mirror + runtime rollback.
                return Err(crate::error::AppError::from(e));
            }
            // Direct command owns rollback of what it persisted and stopped.
            let mut notes = Vec::new();
            let cfg_rb = persist_mcp_with(&app, before.clone(), &persist).await;
            if let Err(re) = &cfg_rb {
                notes.push(format!("配置回滚失败: {}", re));
            }
            crate::mcp::sync_settings(&app);
            if before.enabled {
                if let Err(re) = start_server(app.clone(), before.clone()).await {
                    notes.push(format!("原监听器恢复失败: {}", re));
                }
            }
            if notes.is_empty() {
                Err(crate::error::AppError::from(format!(
                    "{}（已自动回滚到应用前的配置与原监听器，本次修改未生效）",
                    e
                )))
            } else {
                Err(crate::error::AppError::io(format!(
                    "MCP 应用失败: {e}；且补偿未完全成功: {}（请检查状态并重新加载设置）",
                    notes.join("；")
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::audit;
    use crate::storage::config::{normalize_mcp_server, McpExposedSkill};
    use futures_util::stream::{self, StreamExt};
    use rmcp::model::CallToolRequestParams;
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        StreamableHttpClientWorker,
    };
    use rmcp::{serve_client, ClientHandler};
    use std::time::Duration;

    #[derive(Clone, Default)]
    struct TestClientHandler;
    impl ClientHandler for TestClientHandler {}

    fn skill(id: &str, content: &str) -> McpExposedSkill {
        McpExposedSkill {
            id: id.into(),
            name: format!("Skill {id}"),
            description: String::new(),
            content: content.into(),
        }
    }

    fn random_token() -> String {
        format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        )
    }

    /// Build a real `AppHandle<Wry>` on a non-main test thread without
    /// creating any window / WebView2 and without touching the real app's
    /// app-data directory.
    ///
    /// Why this works on Windows CI: tao panics when an EventLoop is built off
    /// the main thread UNLESS `EventLoopBuilderExtWindows::with_any_thread(true)`
    /// is set. `tauri::Builder::any_thread()` makes tauri-runtime-wry call its
    /// `new_any_thread` constructor, which passes `with_any_thread(true)` on
    /// Windows. `Builder::build` does not run the event loop or call `setup`
    /// (and we clear `app.windows` too), so zero WebView2 windows are created.
    fn build_test_app(mcp_cfg: McpServerSettings) -> tauri::App {
        let mut mcp_cfg = mcp_cfg;
        mcp_cfg.audit_log_persist = false; // never write user app-data files in tests
        let state = SettingsState::new();
        state.0.lock().mcp_server = mcp_cfg;

        let mut context = tauri::generate_context!();
        context.config_mut().app.windows.clear();
        context.config_mut().identifier =
            format!("com.xbrowser.mcp-test.{}", uuid::Uuid::new_v4().simple());

        let builder = tauri::Builder::<tauri::Wry>::default();
        #[cfg(any(windows, target_os = "linux"))]
        let builder = builder.any_thread();

        builder
            .manage(state)
            .manage(McpServerState::new())
            .manage(audit::McpAuditLog::new())
            .manage(crate::webview_manager::WebviewManager::new())
            .build(context)
            .expect("build test app")
    }

    /// End-to-end over a REAL HTTP socket (`axum::serve` on `127.0.0.1:0` with
    /// graceful shutdown) using the production `/mcp` router + Bearer
    /// `auth_middleware` + rmcp Streamable HTTP client:
    /// - correct token: initialize handshake, `tools/list`, `tools/call`
    ///   (`list_tabs`), and tool audit rows recorded;
    /// - wrong token: rmcp initialize rejected, raw HTTP 401 then 429 after
    ///   backoff kicks in, 500-request brute-force burst all rejected with
    ///   401/429 and never executes any tool;
    /// - security audit: `<auth>` and `<rate_limit>` summaries are present,
    ///   rate-limited/aggregated (never flooding the 5000 ring), and never
    ///   contain the token or `Authorization` header;
    /// - valid token still authenticates while that source IP is locked out;
    /// - server shuts down gracefully and releases its socket.
    ///
    /// Not ignored on Windows (no window / WebView2 is built, so tao's main-
    /// thread restriction is handled via `Builder::any_thread()`).
    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn http_server_serves_tools_to_client() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        AUTH_FAILURES.lock().clear();
        let token = random_token();
        let wrong_token = format!("bad-{}", uuid::Uuid::new_v4().simple());

        let cfg = McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 16699,
            api_key: token.clone(),
            audit_log_persist: false,
            audit_log_max_entries: 5000,
            exposed_skills: vec![skill("demo-skill", "Demo instructions body")],
            ..Default::default()
        };
        let app = build_test_app(cfg);
        let app_handle = app.handle().clone();

        // OS-assigned ephemeral port (no bind-then-drop TOCTOU race).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");

        let router = mcp_router(app_handle.clone(), true);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        // 1. Correct Bearer token: rmcp auth_header expects the BARE token
        // (rmcp's reqwest transport calls `.bearer_auth(value)` which prepends
        // "Bearer " itself — passing "Bearer ..." produced "Bearer Bearer ...").
        let good_cfg =
            StreamableHttpClientTransportConfig::with_uri(url.clone()).auth_header(token.clone());
        crate::net::ensure_crypto_provider();
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build http client");
        let transport =
            StreamableHttpClientTransport::<reqwest::Client>::spawn(StreamableHttpClientWorker::<
                reqwest::Client,
            >::new(
                http_client.clone(),
                good_cfg,
            ));
        let running = serve_client(TestClientHandler, transport)
            .await
            .expect("correct token must pass initialize handshake");

        let info = running.peer_info().expect("server info after initialize");
        assert!(
            info.capabilities.tools.is_some(),
            "tools capability declared"
        );

        let tools = running
            .list_all_tools()
            .await
            .expect("tools/list should succeed");
        assert!(tools.len() >= 40, "expected 40+ tools, got {}", tools.len());
        assert!(tools.iter().any(|t| t.name == "list_tabs"));
        assert!(tools.iter().any(|t| t.name == "load_skill"));

        let tabs_res = running
            .call_tool(CallToolRequestParams::new("list_tabs"))
            .await
            .expect("tools/call list_tabs should reach handler");
        assert_ne!(tabs_res.is_error, Some(true), "{tabs_res:?}");
        let tabs_json = serde_json::to_string(&tabs_res).unwrap();
        assert!(tabs_json.contains("tabs"), "{tabs_json}");

        // Tool audit rows were recorded in memory; valid calls logged no auth failure.
        let entries = audit::snapshot(&app_handle);
        assert!(!entries.iter().any(|e| e.tool == "<auth>"));
        let tool_calls_before = entries.iter().filter(|e| e.tool == "list_tabs").count();
        assert!(tool_calls_before >= 1, "list_tabs call audited");

        // 2. Wrong token: rmcp initialize fails and never calls tools.
        let bad_transport_config = StreamableHttpClientTransportConfig::with_uri(url.clone())
            .auth_header(wrong_token.clone());
        let bad_http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build bad http client");
        let bad_transport =
            StreamableHttpClientTransport::<reqwest::Client>::spawn(StreamableHttpClientWorker::<
                reqwest::Client,
            >::new(
                bad_http,
                bad_transport_config,
            ));
        let bad_init = serve_client(TestClientHandler, bad_transport).await;
        assert!(bad_init.is_err(), "wrong token must fail initialize");

        // 3. Raw HTTP wrong-token POSTs: observe 401 first, then 429 once the
        // per-IP failure backoff locks out (within <= 20 sequential tries).
        let raw_http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("raw http client");
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        });
        let mut saw_401 = false;
        let mut saw_429 = false;
        for _ in 0..20 {
            let resp = raw_http
                .post(&url)
                .header("Authorization", format!("Bearer {wrong_token}"))
                .json(&body)
                .send()
                .await
                .expect("send unauthorized request");
            let status = resp.status().as_u16();
            assert!(status == 401 || status == 429, "unexpected status {status}");
            if status == 401 {
                saw_401 = true;
            } else {
                saw_429 = true;
                break;
            }
        }
        assert!(saw_401, "wrong token returns 401 before lockout");
        assert!(saw_429, "repeated wrong tokens trigger 429 lockout");

        // Also: missing Authorization header is 401 (note: IP may currently be
        // locked out from the loop above, in which case missing/invalid token
        // returns 429 until backoff expires — so only assert 401/429 here).
        let no_header = raw_http.post(&url).json(&body).send().await.unwrap();
        assert!(matches!(no_header.status().as_u16(), 401 | 429));

        // 4. High-frequency brute-force burst from this source IP: every
        // request rejected, none reaches call_tool, and security audit
        // aggregation keeps the ring small and free of secrets.
        let statuses: Vec<u16> = stream::iter(0..500)
            .map(|_| {
                let raw_http = raw_http.clone();
                let url = url.clone();
                let wrong_token = wrong_token.clone();
                let body = body.clone();
                async move {
                    raw_http
                        .post(&url)
                        .header("Authorization", format!("Bearer {wrong_token}"))
                        .json(&body)
                        .send()
                        .await
                        .map(|r| r.status().as_u16())
                        .unwrap_or(0)
                }
            })
            .buffer_unordered(32)
            .collect()
            .await;
        assert_eq!(statuses.len(), 500);
        for s in statuses {
            assert!(s == 401 || s == 429, "burst request got {s}");
        }

        let entries = audit::snapshot(&app_handle);
        assert_eq!(
            entries.iter().filter(|e| e.tool == "list_tabs").count(),
            tool_calls_before,
            "rejected requests must never invoke tools"
        );
        assert!(
            entries.iter().any(|e| {
                e.tool == "<auth>" && !e.ok && e.error.as_deref() == Some("authentication failed")
            }),
            "401 auth failure present in audit"
        );
        assert!(
            entries.iter().any(|e| {
                e.tool == "<rate_limit>" && !e.ok && e.error.as_deref() == Some("rate limited")
            }),
            "429 rate-limit summary present in audit"
        );
        let security_rows = entries
            .iter()
            .filter(|e| e.tool == "<auth>" || e.tool == "<rate_limit>")
            .count();
        assert!(
            security_rows <= 12 && entries.len() < 100,
            "auth flood must be aggregated, got {security_rows} security rows / {} total",
            entries.len()
        );
        let serialized = serde_json::to_string(&entries).unwrap();
        assert!(!serialized.contains(&wrong_token), "leaked wrong token");
        assert!(!serialized.contains(&token), "leaked real token");
        assert!(!serialized.contains("Authorization"), "leaked header name");
        assert!(!serialized.contains("Bearer"), "leaked auth scheme string");

        // 5. Correct token is NEVER locked out by unrelated failed attempts
        // on the shared loopback address.
        let good_cfg2 =
            StreamableHttpClientTransportConfig::with_uri(url.clone()).auth_header(token.clone());
        let transport2 =
            StreamableHttpClientTransport::<reqwest::Client>::spawn(StreamableHttpClientWorker::<
                reqwest::Client,
            >::new(
                http_client, good_cfg2
            ));
        let mut running2 = serve_client(TestClientHandler, transport2)
            .await
            .expect("correct token still authenticates while IP lockout active");
        let tools2 = running2.list_all_tools().await.expect("second tools/list");
        assert_eq!(tools2.len(), tools.len());
        let _ = tokio::time::timeout(Duration::from_secs(2), running2.close()).await;

        // 6. Clean teardown: close MCP client sessions and gracefully stop
        // the axum server so no port/task is left hanging.
        let mut running = running;
        let _ = tokio::time::timeout(Duration::from_secs(2), running.close()).await;
        let _ = shutdown_tx.send(());
        if tokio::time::timeout(Duration::from_secs(3), &mut server_task)
            .await
            .is_err()
        {
            server_task.abort();
            let _ = server_task.await;
        }
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "listener socket released after shutdown"
        );
        audit::flush_blocking(&app_handle);
        drop(app);
        AUTH_FAILURES.lock().clear();
    }

    /// `start_server` / status consistency: failed bind never sets running,
    /// and a running server reports `running = true` until its task stops.
    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_server_bind_failure_and_lifecycle_keep_running_flag_accurate() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = occupied.local_addr().unwrap().port();

        let cfg = McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            port: busy_port,
            api_key: random_token(),
            ..Default::default()
        };
        let app = build_test_app(cfg.clone());
        let handle = app.handle().clone();

        // `SettingsState` mirrors what spawn/apply reads from the store.
        handle.state::<SettingsState>().0.lock().mcp_server = cfg.clone();

        let res = start_server(handle.clone(), cfg.clone()).await;
        assert!(res.is_err(), "binding an occupied port must fail");
        let st = get_mcp_server_status(handle.clone());
        assert!(!st.running, "failed bind must not report running");
        assert!(
            handle.state::<McpServerState>().handle.lock().is_none(),
            "failed bind must not install a server handle"
        );

        // Now free the port and start for real (retry a fresh OS port if a
        // background process grabbed this one in the tiny gap).
        drop(occupied);
        let mut started = None;
        for attempt in 0..3 {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            let mut c = cfg.clone();
            c.port = port;
            match start_server(handle.clone(), c).await {
                Ok(s) => {
                    started = Some(s);
                    break;
                }
                Err(_) if attempt < 2 => continue,
                Err(e) => panic!("bind free port failed: {e}"),
            }
        }
        assert!(started.is_some());
        assert!(get_mcp_server_status(handle.clone()).running);

        // Stop exactly like apply_mcp_server does and verify status flips.
        let old_task = { handle.state::<McpServerState>().handle.lock().take() };
        if let Some(h) = old_task {
            h.abort();
            let _ = h.await;
        }
        handle
            .state::<McpServerState>()
            .alive
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!get_mcp_server_status(handle).running);
        drop(app);
    }

    /// The status mirrors what `tools/list` actually advertises: file transfer
    /// tools disappear when the server is bound beyond loopback (while the
    /// settings checklist still shows the full catalog so the user can pick).
    #[test]
    fn status_hides_local_file_tools_outside_local_mode() {
        let local = McpServerSettings {
            host: "127.0.0.1".into(),
            ..Default::default()
        };
        let st = McpServerStatus::from_cfg(&local, true, None);
        assert!(st.local_mode);
        for name in ["upload_file", "download", "list_downloads"] {
            assert!(st.tools.iter().any(|t| t == name), "missing {name}");
        }
        let mut lan = local.clone();
        lan.host = "0.0.0.0".into();
        let st = McpServerStatus::from_cfg(&lan, true, None);
        assert!(!st.local_mode);
        for name in ["upload_file", "download", "list_downloads"] {
            assert!(!st.tools.iter().any(|t| t == name), "{name} must be hidden");
            assert!(
                st.all_tools.iter().any(|t| t == name),
                "{name} stays in catalog"
            );
        }
    }

    /// Audit settings are read on every call (like exec mode), so changing
    /// them must never restart the listener / drop connected clients.
    #[test]
    fn audit_settings_do_not_need_a_listener_restart() {
        let base = McpServerSettings::default();
        let mut changed = base.clone();
        changed.audit_log_persist = true;
        changed.audit_log_max_entries = 500;
        assert!(!needs_restart(&base, &changed));
        // Listener-relevant changes still restart.
        changed.exposed_tools = vec!["navigate".into()];
        assert!(needs_restart(&base, &changed));
    }

    /// `exposed_skills` selection changes restart so clients reconnect and
    /// refresh `prompts/list` (rmcp 3.1 list_changed needs opt-in subscription),
    /// while editing only the skill `content` snapshots stays live and does not
    /// restart the listener.
    #[test]
    fn exposed_skills_selection_restarts_but_content_edits_do_not() {
        let base = McpServerSettings {
            exposed_skills: vec![skill("alpha", "body v1"), skill("beta", "body v1")],
            ..Default::default()
        };
        assert!(!needs_restart(&base, &base));

        // Content-only snapshot update: prompts/get & load_skill read live.
        let mut content_only = base.clone();
        content_only.exposed_skills[0].content = "body v2 (updated)".into();
        content_only.exposed_skills[1].content = "totally new body".into();
        assert!(!needs_restart(&base, &content_only));

        // Selection set changes: restart listener.
        let mut add_skill = base.clone();
        add_skill.exposed_skills.push(skill("gamma", "g"));
        assert!(needs_restart(&base, &add_skill));

        let mut remove_skill = base.clone();
        remove_skill.exposed_skills.pop();
        assert!(needs_restart(&base, &remove_skill));

        let mut rename_id = base.clone();
        rename_id.exposed_skills[0].id = "alpha-renamed".into();
        assert!(needs_restart(&base, &rename_id));

        // Duplicating an existing id does not change the deduped selection key.
        let mut duplicate = base.clone();
        let dup = base.exposed_skills[0].clone();
        duplicate.exposed_skills.push(dup);
        assert!(!needs_restart(&base, &duplicate));
    }

    fn normalized_cfg(host: &str) -> McpServerSettings {
        let mut cfg = McpServerSettings {
            enabled: true,
            host: host.to_string(),
            port: 16699,
            api_key: "t".repeat(crate::storage::MIN_MCP_TOKEN_LEN),
            ..Default::default()
        };
        normalize_mcp_server(&mut cfg).expect("normalize host");
        cfg
    }

    /// File transfer tools are gated on "local mode": only loopback bind
    /// hosts qualify. A LAN-bound server exposes the browser to remote clients
    /// and must not hand them the local disk.
    #[test]
    fn local_mode_is_loopback_only() {
        for host in [
            "127.0.0.1",
            "127.0.0.2",
            "localhost",
            "LOCALHOST",
            "::1",
            "[::1]",
            "0:0:0:0:0:0:0:1",
        ] {
            assert!(is_loopback_host(host), "{host} must count as local mode");
        }
        for host in ["0.0.0.0", "192.168.1.20", "10.0.0.5", "example.com", ""] {
            assert!(
                !is_loopback_host(host),
                "{host} must NOT count as local mode"
            );
        }
    }

    /// Cross-layer check through production `normalize_mcp_server`: the value
    /// actually stored in `SettingsState` / `cfg.host` (trimmed, IPv6 bracketed)
    /// must still be judged loopback — and tricky lookalikes must NOT become
    /// loopback just because of string substrings.
    #[test]
    fn local_mode_after_normalize_is_loopback_only() {
        for raw in [
            "127.0.0.1",
            "  127.0.0.1  ",
            "localhost",
            "LOCALHOST",
            "  LocalHost\t",
            "::1",
            "  ::1  ",
            "[::1]",
            " [::1] ",
            "0:0:0:0:0:0:0:1",
            " ::ffff:127.0.0.1 ",
        ] {
            let cfg = normalized_cfg(raw);
            assert!(
                is_loopback_host(&cfg.host),
                "normalized host {:?} (from {raw:?}) must be loopback",
                cfg.host
            );
            let st = McpServerStatus::from_cfg(&cfg, true, None);
            assert!(st.local_mode, "{raw} normalized {} local_mode", cfg.host);
            assert!(st.tools.iter().any(|t| t == "upload_file"));
        }

        // Explicit check on IPv6 bracket normalization + URL formatting.
        assert_eq!(normalized_cfg("::1").host, "[::1]");
        assert_eq!(normalized_cfg(" ::1 ").host, "[::1]");
        assert_eq!(mcp_url("[::1]", 16699), "http://[::1]:16699/mcp");

        // 0.0.0.0 / unspecified / LAN are valid explicit non-loopback binds
        // (allowed with token by product policy) but NEVER local mode.
        for raw in [
            "0.0.0.0",
            " 0.0.0.0 ",
            "::",
            "[::]",
            "0:0:0:0:0:0:0:0",
            "192.168.1.20",
            "10.0.0.5",
            // String lookalikes that contain "::1" or "localhost" as substring
            // but are NOT loopback:
            "localhost.evil.com",
            "127.0.0.1.evil.com",
        ] {
            let cfg = normalized_cfg(raw);
            assert!(
                !is_loopback_host(&cfg.host),
                "normalized host {:?} (from {raw:?}) must NOT be loopback",
                cfg.host
            );
            let st = McpServerStatus::from_cfg(&cfg, true, None);
            assert!(!st.local_mode, "{raw} must not enable local_mode");
            for name in ["upload_file", "download", "list_downloads"] {
                assert!(
                    !st.tools.iter().any(|t| t == name),
                    "{name} hidden for {raw}"
                );
            }
        }

        // Invalid hosts are rejected by normalize itself.
        // Unbracketed IPv6+port lookalike "::1:16699" is invalid host syntax
        // and is rejected outright by normalize_mcp_server.
        for bad in [
            "",
            "   ",
            "[::1",
            "[not-ipv6]",
            "fe80::1%eth0:bad",
            "::1:16699",
        ] {
            let mut cfg = McpServerSettings {
                enabled: true,
                host: bad.to_string(),
                port: 16699,
                api_key: "t".repeat(crate::storage::MIN_MCP_TOKEN_LEN),
                ..Default::default()
            };
            assert!(
                normalize_mcp_server(&mut cfg).is_err(),
                "{bad:?} must fail normalize_mcp_server"
            );
        }
    }

    /// The throttle is the only thing between a guessable-token attacker and
    /// the browser: free for the first few tries (a stale client config is a
    /// common, harmless cause), then growing, and never growing without bound.
    #[test]
    fn auth_backoff_is_free_then_doubles_and_caps() {
        use std::time::Duration;
        for n in 0..AUTH_FREE_ATTEMPTS {
            assert_eq!(
                auth_backoff(n),
                Duration::ZERO,
                "{n} failures must not lock out"
            );
        }
        assert_eq!(auth_backoff(AUTH_FREE_ATTEMPTS), Duration::from_secs(1));
        assert_eq!(auth_backoff(AUTH_FREE_ATTEMPTS + 1), Duration::from_secs(2));
        assert_eq!(auth_backoff(AUTH_FREE_ATTEMPTS + 2), Duration::from_secs(4));
        // Capped at a minute: a long brute force must not push the wait to
        // hours, and a huge counter must not overflow into a zero wait.
        let cap = auth_backoff(AUTH_FREE_ATTEMPTS + 6);
        assert_eq!(cap, Duration::from_secs(60));
        assert_eq!(auth_backoff(u32::MAX), cap);
        // Never shrinks as failures accumulate.
        for n in AUTH_FREE_ATTEMPTS..AUTH_FREE_ATTEMPTS + 12 {
            assert!(
                auth_backoff(n + 1) >= auth_backoff(n),
                "backoff must not shrink at {n}"
            );
        }
    }

    fn test_mcp_cfg(port: u16, enabled: bool) -> McpServerSettings {
        McpServerSettings {
            enabled,
            host: "127.0.0.1".into(),
            port,
            api_key: "test-local-token-0123456789abcdef".into(),
            audit_log_persist: false,
            ..Default::default()
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_apply_rolls_back_persisted_config_and_listener_on_bind_failure() {
        let before = test_mcp_cfg(free_port(), true);
        let mut after = before.clone();
        after.port = free_port();
        while after.port == before.port {
            after.port = free_port();
        }

        let app = build_test_app(before.clone());
        let handle = app.handle().clone();
        start_server(handle.clone(), before.clone())
            .await
            .expect("initial listener");
        assert!(running_flag(&handle));

        // Occupy target port for the whole attempt so bind MUST fail.
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        after.port = occupied.local_addr().unwrap().port();

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_persist = calls.clone();
        let persist: PersistMcpFn = std::sync::Arc::new(move |app, cfg| {
            calls_for_persist.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let st = app.state::<SettingsState>();
            st.0.lock().mcp_server = cfg;
            Ok(())
        });

        let err = apply_mcp_server_inner(handle.clone(), after, false, None, persist)
            .await
            .expect_err("busy target port must fail apply");
        assert!(err.to_string().contains("已自动回滚"), "error: {err}");
        // persist called twice: attempted `after` and rollback `before`.
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let now_cfg = handle.state::<SettingsState>().0.lock().mcp_server.clone();
        assert_eq!(now_cfg.port, before.port);
        assert_eq!(now_cfg.api_key, before.api_key);
        assert!(now_cfg.enabled);
        assert!(running_flag(&handle), "previous listener restored");
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", before.port))
            .await
            .is_ok());

        stop_listener(&handle).await;
        drop(app);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_apply_from_disabled_rolls_back_to_disabled_on_bind_failure() {
        let before = test_mcp_cfg(free_port(), false);
        assert!(!before.enabled);
        let app = build_test_app(before.clone());
        let handle = app.handle().clone();

        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut requested = before.clone();
        requested.enabled = true;
        requested.port = occupied.local_addr().unwrap().port();

        let persist: PersistMcpFn = std::sync::Arc::new(|app, cfg| {
            app.state::<SettingsState>().0.lock().mcp_server = cfg;
            Ok(())
        });
        assert!(
            apply_mcp_server_inner(handle.clone(), requested, false, None, persist)
                .await
                .is_err()
        );
        let now_cfg = handle.state::<SettingsState>().0.lock().mcp_server.clone();
        assert!(!now_cfg.enabled, "config rolled back to disabled");
        assert_eq!(now_cfg.port, before.port);
        assert!(!running_flag(&handle), "server remains stopped");
        drop(app);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_if_changed_never_persists_again_and_bulk_owner_handles_rollback() {
        let before = test_mcp_cfg(free_port(), false);
        let mut after = before.clone();
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        after.enabled = true;
        after.port = occupied.local_addr().unwrap().port();
        let app = build_test_app(after.clone());
        let handle = app.handle().clone();

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = calls.clone();
        let persist: PersistMcpFn = std::sync::Arc::new(move |_, _| {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        assert!(apply_mcp_server_inner(
            handle.clone(),
            after.clone(),
            false,
            Some(before.clone()),
            persist.clone(),
        )
        .await
        .is_err());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "already persisted"
        );
        assert!(!running_flag(&handle));

        // Live-only field changes with healthy matching listener: exercise the
        // REAL production apply_if_changed early-return path (it performs no
        // persistence/keyring write on this branch).
        let mut running_before = before.clone();
        running_before.enabled = true;
        running_before.port = free_port();
        handle.state::<SettingsState>().0.lock().mcp_server = running_before.clone();
        start_server(handle.clone(), running_before.clone())
            .await
            .unwrap();
        let mut exec_only = running_before.clone();
        exec_only.exec_mode = crate::agent::exec_mode::ExecutionMode::Manual;
        handle.state::<SettingsState>().0.lock().mcp_server = exec_only.clone();
        apply_if_changed(handle.clone(), running_before.clone())
            .await
            .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(running_flag(&handle), "healthy listener kept alive");

        stop_listener(&handle).await;
        drop(app);
    }

    #[test]
    fn clear_alive_if_current_ignores_stale_generations() {
        let alive = std::sync::atomic::AtomicBool::new(true);
        let gen = std::sync::atomic::AtomicU64::new(2);
        // Old generation 1 task exiting late must NOT clear generation 2's flag.
        clear_alive_if_current(&alive, &gen, 1);
        assert!(alive.load(std::sync::atomic::Ordering::SeqCst));
        // Current generation exiting DOES clear it.
        clear_alive_if_current(&alive, &gen, 2);
        assert!(!alive.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn auth_client_key_groups_ipv6_by_64_and_maps_ipv4_mapped() {
        let v4: std::net::IpAddr = "192.168.1.10".parse().unwrap();
        assert_eq!(auth_client_key(v4), "192.168.1.10");
        let mapped: std::net::IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(auth_client_key(mapped), "127.0.0.1");
        let a: std::net::IpAddr = "2001:db8:1234:5678::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1234:5678:abcd::99".parse().unwrap();
        let c: std::net::IpAddr = "2001:db8:1234:5679::1".parse().unwrap();
        assert_eq!(auth_client_key(a), auth_client_key(b));
        assert_ne!(auth_client_key(a), auth_client_key(c));
        assert_eq!(auth_client_key(a), "2001:db8:1234:5678::/64");
    }

    #[test]
    fn prune_auth_failures_keeps_active_offenders_across_ip_spray() {
        use std::time::{Duration, Instant};
        // Case 1: stale entries are dropped by retain while a recent offender stays.
        let now = Instant::now();
        let mut map = std::collections::HashMap::new();
        map.insert("9.9.9.9".to_string(), (12u32, now));
        for i in 0..AUTH_FAILURE_TRACK_MAX + 20 {
            map.insert(
                format!("10.0.{}.{}", (i / 256) % 250, i % 256),
                (1, now - Duration::from_secs(16 * 60)),
            );
        }
        prune_auth_failures(&mut map, now);
        assert_eq!(
            map.len(),
            1,
            "stale entries dropped without wiping active one"
        );
        assert!(map.contains_key("9.9.9.9"));

        // Case 2: repeated >cap sprays of RECENT IPs never wipe an active
        // locked-out offender (last failure just happened, max backoff 60s).
        for round in 0..8 {
            for i in 0..(AUTH_FAILURE_TRACK_MAX + 50) {
                let ip = format!("10.{}.{}.{}", (i / 256) % 250, i % 256, (i % 250) + 1);
                let last = now - Duration::from_secs(5 + ((i + round) % 100) as u64);
                map.entry(ip).or_insert((3, last));
            }
            map.insert("9.9.9.9".to_string(), (20, now));
            prune_auth_failures(&mut map, now);
            assert!(
                map.contains_key("9.9.9.9"),
                "round {round}: active offender must survive eviction"
            );
            assert!(
                map.len() < AUTH_FAILURE_TRACK_MAX + 50,
                "round {round}: table stays bounded (got {})",
                map.len()
            );
        }
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_apply_inner_serializes_and_leaves_matching_listener() {
        let initial = test_mcp_cfg(free_port(), false);
        let app = build_test_app(initial.clone());
        let handle = app.handle().clone();

        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let persist_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (active_c, max_c, count_c) =
            (active.clone(), max_active.clone(), persist_count.clone());
        let persist: PersistMcpFn = std::sync::Arc::new(move |app, cfg| {
            let now_active = active_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            max_c.fetch_max(now_active, std::sync::atomic::Ordering::SeqCst);
            count_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Hold the critical section long enough that an un-serialized
            // caller would overlap inside persist.
            std::thread::sleep(Duration::from_millis(60));
            app.state::<SettingsState>().0.lock().mcp_server = cfg;
            active_c.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });

        let mut tasks = Vec::new();
        let mut ports = Vec::new();
        for _ in 0..3 {
            let mut cfg = initial.clone();
            cfg.enabled = true;
            cfg.port = free_port();
            ports.push(cfg.port);
            let h = handle.clone();
            let p = persist.clone();
            tasks.push(tokio::spawn(async move {
                apply_mcp_server_inner(h, cfg, false, None, p).await
            }));
        }
        for t in tasks {
            t.await
                .expect("apply task joined")
                .expect("serialized apply succeeds");
        }

        assert_eq!(persist_count.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(
            max_active.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "lifecycle_lock must serialize concurrent apply transactions"
        );
        assert!(running_flag(&handle), "final listener running");
        let live_port = handle.state::<SettingsState>().0.lock().mcp_server.port;
        assert!(
            ports.contains(&live_port),
            "live config port {live_port} must be one of the applied ports {ports:?}"
        );
        assert_eq!(get_mcp_server_status(handle.clone()).port, live_port);
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", live_port))
                .await
                .is_ok(),
            "listener actually bound on live config port {live_port}"
        );

        let server_state = handle.state::<McpServerState>();
        let _life = server_state.lifecycle_lock.lock().await;
        stop_listener(&handle).await;
        drop(_life);
        drop(app);
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn old_generation_exit_cannot_clear_new_listener_alive_flag() {
        let port1 = free_port();
        let cfg1 = test_mcp_cfg(port1, true);
        let app = build_test_app(cfg1.clone());
        let handle = app.handle().clone();

        start_server(handle.clone(), cfg1)
            .await
            .expect("first listener starts");
        let state = handle.state::<McpServerState>();
        let gen1 = state.server_gen.load(std::sync::atomic::Ordering::SeqCst);
        assert!(get_mcp_server_status(handle.clone()).running);

        let port2 = free_port();
        let cfg2 = test_mcp_cfg(port2, true);
        start_server(handle.clone(), cfg2)
            .await
            .expect("second listener starts");
        let gen2 = state.server_gen.load(std::sync::atomic::Ordering::SeqCst);
        assert!(gen2 > gen1, "server_gen advances per start");
        assert!(get_mcp_server_status(handle.clone()).running);

        // Simulate gen1's background task finishing AFTER gen2 started.
        clear_alive_if_current(&state.alive, &state.server_gen, gen1);
        assert!(
            get_mcp_server_status(handle.clone()).running,
            "stale generation exit must not clear alive"
        );
        // Simulate gen2's own task exiting: now alive flips to false.
        clear_alive_if_current(&state.alive, &state.server_gen, gen2);
        assert!(!get_mcp_server_status(handle.clone()).running);
        handle
            .state::<McpServerState>()
            .alive
            .store(true, std::sync::atomic::Ordering::SeqCst);

        stop_listener(&handle).await;
        assert!(!get_mcp_server_status(handle).running);
        drop(app);
    }

    #[test]
    fn origin_allowed_handles_null_loopback_and_lan_host_matching() {
        // Missing / empty Origin: native MCP clients pass.
        assert!(origin_allowed("", None));
        assert!(origin_allowed("", Some("127.0.0.1:16699")));
        // "null" opaque origins are never legitimate remote MCP callers.
        assert!(!origin_allowed("null", Some("127.0.0.1:16699")));
        assert!(!origin_allowed("NULL", Some("localhost:16699")));

        // Loopback origins are allowed across ports by documented policy.
        assert!(origin_allowed(
            "http://localhost:3000",
            Some("127.0.0.1:16699")
        ));
        assert!(origin_allowed(
            "http://127.0.0.1:9999",
            Some("localhost:16699")
        ));
        assert!(origin_allowed("http://[::1]:3000", Some("127.0.0.1:16699")));

        // Remote web origin rebound to loopback or LAN is rejected.
        assert!(!origin_allowed(
            "http://evil.example",
            Some("127.0.0.1:16699")
        ));
        assert!(!origin_allowed(
            "https://evil.example",
            Some("192.168.1.20:16699")
        ));
        assert!(!origin_allowed("http://192.168.1.20:16699", None));

        // Same-origin LAN pages (IP or machine name, case-insensitive) pass.
        assert!(origin_allowed(
            "http://192.168.1.20:16699",
            Some("192.168.1.20:16699")
        ));
        assert!(
            !origin_allowed("http://192.168.1.20:16699", Some("192.168.1.20")),
            "explicit non-default origin port vs default Host port mismatch"
        );
        assert!(origin_allowed(
            "http://mypc.local:16699",
            Some("MYPC.LOCAL:16699")
        ));
        assert!(!origin_allowed(
            "http://192.168.1.21:16699",
            Some("192.168.1.20:16699")
        ));

        // Malformed / non-http(s) origins rejected.
        assert!(!origin_allowed("not a url", Some("127.0.0.1:16699")));
        assert!(!origin_allowed(
            "chrome-extension://abcdef",
            Some("127.0.0.1:16699")
        ));

        // Host header parser rejects ambiguous authorities.
        assert_eq!(
            split_host_header("[::1]:16699"),
            Some(("::1".to_string(), Some(16699)))
        );
        assert_eq!(split_host_header("::1:16699"), None);
        assert_eq!(split_host_header("example.com/path"), None);
        assert_eq!(split_host_header("example.com:"), None);
    }

    #[test]
    fn origin_allowed_matches_non_loopback_ipv6_host_and_port() {
        // Same non-loopback IPv6 origin and Host (with brackets on both sides).
        assert!(origin_allowed(
            "http://[fd00::1]:16699",
            Some("[fd00::1]:16699")
        ));
        assert!(origin_allowed(
            "http://[2001:db8::5]:16699",
            Some("[2001:db8::5]:16699")
        ));
        // Equivalent IPv6 spellings (case / zero compression) still match.
        assert!(origin_allowed(
            "http://[fd00::1]:16699",
            Some("[FD00:0:0:0:0:0:0:1]:16699")
        ));
        assert!(origin_allowed(
            "http://[2001:db8::5]:16699",
            Some("[2001:0db8:0000:0000:0000:0000:0000:0005]:16699")
        ));

        // Different IPv6 address, different port, or missing non-default port
        // in Host must still be rejected.
        assert!(!origin_allowed(
            "http://[fd00::1]:16699",
            Some("[fd00::2]:16699")
        ));
        assert!(!origin_allowed(
            "http://[fd00::1]:16699",
            Some("[fd00::1]:16700")
        ));
        assert!(!origin_allowed("http://[fd00::1]:16699", Some("[fd00::1]")));
        // Explicit default port (or omitted origin port) matches portless Host.
        assert!(origin_allowed("http://[fd00::1]:80", Some("[fd00::1]")));
        assert!(origin_allowed("http://[fd00::1]", Some("[fd00::1]")));
        assert!(!origin_allowed(
            "http://[fd00::1]:16699",
            Some("192.168.1.20:16699")
        ));
        assert!(!origin_allowed("http://[fd00::1]:16699", None));

        // IPv6 loopback still short-circuits via is_loopback_host.
        assert!(origin_allowed("http://[::1]:3000", Some("[::1]:16699")));
    }

    #[tokio::test]
    async fn listener_cancellation_notifies_watchers_and_fires_hook() {
        let hook_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hook_calls.clone();
        let token = ListenerCancellation::with_cancel_hook(move || {
            h2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(!token.is_cancelled());
        let waiter = {
            let t = token.clone();
            tokio::spawn(async move { t.cancelled().await })
        };
        tokio::task::yield_now().await;
        token.cancel();
        assert!(token.is_cancelled());
        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("watcher finishes after cancel")
            .expect("watcher joined");
        tokio::time::timeout(Duration::from_secs(1), token.cancelled())
            .await
            .expect("late cancelled() resolves immediately");
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_listener_cancels_token_and_releases_socket() {
        let port = free_port();
        let cfg = test_mcp_cfg(port, true);
        let app = build_test_app(cfg.clone());
        let handle = app.handle().clone();

        start_server(handle.clone(), cfg)
            .await
            .expect("listener starts");
        assert!(running_flag(&handle));
        let token = handle
            .state::<McpServerState>()
            .cancellation
            .lock()
            .clone()
            .expect("cancellation token stored in state");
        assert!(!token.is_cancelled());

        let t0 = std::time::Instant::now();
        stop_listener(&handle).await;
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "graceful stop stays well bounded (took {:?})",
            t0.elapsed()
        );
        assert!(
            token.is_cancelled(),
            "stop_listener must fire listener token"
        );
        assert!(
            handle
                .state::<McpServerState>()
                .cancellation
                .lock()
                .is_none(),
            "stopped token removed from state"
        );
        assert!(!running_flag(&handle));
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err(),
            "socket released after graceful stop"
        );
        drop(app);
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_listener_cancels_inflight_slow_tool_over_http() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        AUTH_FAILURES.lock().clear();
        let port = free_port();
        let cfg = test_mcp_cfg(port, true);
        let app = build_test_app(cfg.clone());
        let handle = app.handle().clone();

        start_server(handle.clone(), cfg.clone())
            .await
            .expect("listener starts");
        let url = format!("http://127.0.0.1:{port}/mcp");
        crate::net::ensure_crypto_provider();
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let transport =
            StreamableHttpClientTransport::<reqwest::Client>::spawn(StreamableHttpClientWorker::<
                reqwest::Client,
            >::new(
                http_client,
                StreamableHttpClientTransportConfig::with_uri(url).auth_header(cfg.api_key.clone()),
            ));
        let running = serve_client(TestClientHandler, transport)
            .await
            .expect("client initializes");
        assert!(!running
            .list_all_tools()
            .await
            .expect("tools/list")
            .is_empty());

        // `wait` sleeps purely on tokio timer (no webview needed) for 60s if
        // NOT cancelled. Listener stop must cancel it immediately.
        let call_task = tokio::spawn({
            let peer = running.peer().clone();
            async move {
                peer.call_tool(
                    CallToolRequestParams::new("wait").with_arguments(
                        serde_json::json!({ "duration_ms": 60_000 })
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                )
                .await
            }
        });
        // Give the request time to reach the handler and start sleeping.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !call_task.is_finished(),
            "slow wait tool is still in flight"
        );

        let stop_start = std::time::Instant::now();
        stop_listener(&handle).await;
        assert!(stop_start.elapsed() < Duration::from_secs(4));

        let joined = tokio::time::timeout(Duration::from_secs(5), call_task)
            .await
            .expect("in-flight call task finishes after listener stop")
            .expect("call task did not panic");
        if let Ok(res) = joined {
            assert_eq!(
                res.is_error,
                Some(true),
                "cancelled slow call must not report success: {res:?}"
            );
        }

        drop(running);
        assert!(!running_flag(&handle));
        drop(app);
        AUTH_FAILURES.lock().clear();
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn auth_middleware_rejects_disabled_server_and_bad_origin() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        AUTH_FAILURES.lock().clear();
        let token = random_token();
        let cfg = McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            api_key: token.clone(),
            audit_log_persist: false,
            ..Default::default()
        };
        let app = build_test_app(cfg);
        let app_handle = app.handle().clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/mcp");
        let router = mcp_router(app_handle.clone(), true);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
        });

        crate::net::ensure_crypto_provider();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "origin-test", "version": "1.0" }
            }
        });
        let post = |body: &serde_json::Value| {
            http.post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json, text/event-stream")
                .header("MCP-Protocol-Version", "2025-03-26")
                .json(body)
        };

        // Sanity: enabled + valid token + no Origin (native client) succeeds.
        let ok_init = post(&init_body).send().await.expect("send init");
        assert_eq!(ok_init.status().as_u16(), 200);
        let session_id = ok_init
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        // 1. enabled=false (published into SettingsState while old listener is
        //    still bound): old client with valid token is rejected immediately.
        app_handle
            .state::<SettingsState>()
            .0
            .lock()
            .mcp_server
            .enabled = false;
        let mut req1 = post(&serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
        }));
        if let Some(sid) = &session_id {
            req1 = req1.header("Mcp-Session-Id", sid.clone());
        }
        let r1 = req1.send().await.unwrap();
        assert_eq!(
            r1.status().as_u16(),
            503,
            "disabled server must reject old requests"
        );

        // Restore enabled so we isolate Origin behaviour below.
        app_handle
            .state::<SettingsState>()
            .0
            .lock()
            .mcp_server
            .enabled = true;

        // 2. Foreign Origin and null Origin rejected with 403; loopback Origin
        //    on another port allowed (policy), no Origin allowed.
        for (origin, expect_forbidden) in [
            ("http://evil.example", true),
            ("null", true),
            ("http://127.0.0.1:9999", false),
        ] {
            let mut req_o = post(&serde_json::json!({
                "jsonrpc": "2.0", "id": 3, "method": "ping"
            }))
            .header("Origin", origin);
            if let Some(sid) = &session_id {
                req_o = req_o.header("Mcp-Session-Id", sid.clone());
            }
            let r = req_o.send().await.unwrap();
            let is_forbidden = r.status().as_u16() == 403;
            assert_eq!(
                is_forbidden,
                expect_forbidden,
                "Origin {origin} unexpected status {}",
                r.status()
            );
        }

        let _ = shutdown_tx.send(());
        if tokio::time::timeout(Duration::from_secs(3), &mut server_task)
            .await
            .is_err()
        {
            server_task.abort();
            let _ = server_task.await;
        }
        audit::flush_blocking(&app_handle);
        drop(app);
        AUTH_FAILURES.lock().clear();
    }

    #[cfg_attr(
        target_os = "macos",
        ignore = "tao EventLoop requires the process main thread on macOS"
    )]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_apply_stops_old_listener_before_failed_restart() {
        let before = test_mcp_cfg(free_port(), true);
        let app = build_test_app(before.clone());
        let handle = app.handle().clone();
        start_server(handle.clone(), before.clone())
            .await
            .expect("initial listener");

        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut after = before.clone();
        after.port = occupied.local_addr().unwrap().port();
        // `save_settings` already wrote `after` into SettingsState before us.
        handle.state::<SettingsState>().0.lock().mcp_server = after.clone();

        let persist: PersistMcpFn =
            std::sync::Arc::new(|_, _| panic!("apply_if_changed path must never call persist"));
        let res =
            apply_mcp_server_inner(handle.clone(), after, false, Some(before.clone()), persist)
                .await;
        assert!(res.is_err(), "busy target port fails start");
        assert!(!running_flag(&handle));
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", before.port))
                .await
                .is_err(),
            "old listener must be stopped immediately, not left serving new SettingsState"
        );
        drop(app);
    }
}

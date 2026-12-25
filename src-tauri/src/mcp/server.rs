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
        match start_server(app.clone(), cfg).await {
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
    let set: std::collections::HashSet<&str> =
        exposed.iter().map(|s| s.as_str()).collect();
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

/// Tracks the running MCP server task so it can be stopped/restarted on demand.
pub struct McpServerState {
    pub handle: parking_lot::Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    /// Set while the serve loop is alive; the spawned task clears it when it
    /// exits (bind/serve error), so status can tell "running" from a leftover
    /// handle without `JoinHandle::is_finished` (not exposed by
    /// `tauri::async_runtime`).
    pub alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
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
            alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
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
/// Cap on tracked clients — stale entries from long-gone clients are dropped
/// wholesale; the throttle only needs recent history.
const AUTH_FAILURE_TRACK_MAX: usize = 256;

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
    let client = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    // Compute lockout state but STILL compare the token: a client presenting
    // the CORRECT token must never be locked out by unrelated failed attempts
    // (on loopback every local client shares the 127.0.0.1 key, so one bad
    // local process could otherwise keep every legitimate client at 429).
    let locked = {
        let map = AUTH_FAILURES.lock();
        map.get(&client)
            .map(|(failures, last)| {
                let wait = auth_backoff(*failures);
                !wait.is_zero() && last.elapsed() < wait
            })
            .unwrap_or(false)
    };
    let token = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.api_key.clone())
        .unwrap_or_default();
    if token.is_empty() {
        // Enabled servers always get a token generated at apply/spawn time —
        // if the stored token is somehow empty anyway, deny rather than serve
        // an unauthenticated remote browser-control endpoint (its tools can
        // execute arbitrary JS / send OS-level keys).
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
        AUTH_FAILURES.lock().remove(&client);
        next.run(req).await
    } else {
        if locked {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed authentication attempts — retry later",
            )
                .into_response();
        }
        {
            let mut map = AUTH_FAILURES.lock();
            if map.len() > AUTH_FAILURE_TRACK_MAX {
                map.clear();
            }
            let entry = map.entry(client).or_insert((0, std::time::Instant::now()));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = std::time::Instant::now();
        }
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
    let bare = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(h);
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|m| m.is_loopback())
        }
        Err(_) => false,
    }
}

/// Bind the listener and serve the MCP endpoint on the given port. Stores the
/// task handle in `McpServerState` so `apply_mcp_server` can stop it later.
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
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("无法监听 {}: {}", bind, e))?;
    log::info!("MCP server listening on {}/mcp", bind);

    // Mark alive before spawning; the task clears the flag when it exits.
    let alive = app.state::<McpServerState>().alive.clone();
    alive.store(true, std::sync::atomic::Ordering::SeqCst);

    let app2 = app.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let app3 = app2.clone();
        // rmcp 默认只放行 loopback Host（防 DNS rebinding），局域网 IP 的
        // 请求会 403 "Host header is not allowed"。本服务监听局域网并凭
        // Bearer Token 认证（auth_middleware），以 Token 作为唯一凭证，
        // 关闭 Host 过滤。
        let config = StreamableHttpServerConfig::default().disable_allowed_hosts();
        // rmcp 默认 5 分钟无 JSON-RPC 消息即关闭会话（挂着的长连接不算活动），
        // 客户端若不按规范在 404 后重新 initialize，之后每次调用都会持续报
        // "Session not found"。本地桌面场景下两次工具调用间空闲超过 5 分钟
        // 很常见，因此放宽到 24 小时（而不是永久）：客户端崩溃/不发 DELETE
        // 就重连时，僵尸会话最终会被回收，而不是无上限累积 task 与 map 项。
        let mut session_manager = LocalSessionManager::default();
        session_manager.session_config.keep_alive =
            Some(std::time::Duration::from_secs(24 * 60 * 60));
        let service = StreamableHttpService::new(
            move || Ok(BrowserMcp::new(app3.clone())),
            session_manager.into(),
            config,
        );
        let router = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(axum::middleware::from_fn_with_state(app2, auth_middleware));
        if let Err(e) = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        {
            log::error!("MCP server error: {}", e);
            *LAST_START_ERROR.lock() = Some(format!("MCP server error: {}", e));
        }
        alive.store(false, std::sync::atomic::Ordering::SeqCst);
    });
    app.state::<McpServerState>()
        .handle
        .lock()
        .replace(handle);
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
/// is snapshotted per connection, so it is.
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
}

/// Apply the persisted MCP settings when the listener-relevant part changed
/// since `before` was read. The global settings save writes `mcp_server`
/// without going through [`apply_mcp_server`], so enabling the server or
/// changing its port used to update the form while the old listener kept
/// running (status said "running" on a port nothing listens on) — and the
/// token the running server enforces is read live, so the UI's token and the
/// enforced one could differ too.
pub async fn apply_if_changed(
    app: AppHandle,
    before: McpServerSettings,
) -> Result<(), crate::error::AppError> {
    let after = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or_default();
    if !needs_restart(&before, &after) {
        // Runtime-read settings (exec mode / whitelist / audit) still take
        // effect immediately without touching the listener.
        crate::mcp::audit::sync_settings(&app);
        return Ok(());
    }
    log::info!("MCP server settings changed via the global save — applying");
    // Pass the pre-save snapshot explicitly: `apply_mcp_server` reads the
    // current SettingsState as its "before", which save_settings_inner has
    // ALREADY updated to `after` — making needs_restart() always false and
    // silently skipping the restart (port changes never rebound; revoked
    // exposed_tools stayed usable by already-connected sessions).
    apply_mcp_server_with_before(app, after, false, Some(before))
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
#[tauri::command]
pub async fn apply_mcp_server(
    app: AppHandle,
    settings: McpServerSettings,
    regenerate_token: bool,
) -> Result<McpServerStatus, crate::error::AppError> {
    apply_mcp_server_with_before(app, settings, regenerate_token, None).await
}

/// Shared implementation of [`apply_mcp_server`]. `before_override` is supplied
/// by [`apply_if_changed`], where the settings store has already been updated
/// by the bulk save and re-reading it would lose the pre-save snapshot.
async fn apply_mcp_server_with_before(
    app: AppHandle,
    settings: McpServerSettings,
    regenerate_token: bool,
    before_override: Option<McpServerSettings>,
) -> Result<McpServerStatus, crate::error::AppError> {
    let before = before_override.unwrap_or_else(|| {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.clone())
            .unwrap_or_default()
    });
    let mut settings = settings;
    if settings.enabled && (regenerate_token || settings.api_key.is_empty()) {
        settings.api_key = generate_token();
    }
    // set_mcp_server_settings flushes the whole settings JSON to disk. This
    // command is async (worker thread) — keep the blocking write off the
    // tokio workers the same way the sync-command paths do (slow disk /
    // antivirus scans otherwise stall every task sharing that worker).
    {
        let app2 = app.clone();
        let s2 = settings.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::storage::set_mcp_server_settings(&app2, s2)
        })
        .await
        .map_err(crate::error::AppError::from)??;
    }
    // Use the normalized, persisted config from here on (sentinel resolution,
    // host bracketing, audit max clamping).
    let after = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or(settings);
    crate::mcp::audit::sync_settings(&app);
    let running = app
        .try_state::<McpServerState>()
        .map(|s| s.alive.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(false);
    if !needs_restart(&before, &after) && after.enabled == running {
        // Only runtime-read settings changed (exec mode, whitelist, audit log).
        // The listener reads them per request, so keep existing client
        // sessions alive instead of dropping/re-binding the port.
        *LAST_START_ERROR.lock() = None;
        return Ok(McpServerStatus::from_cfg(&after, running, None));
    }
    // Stop any running server first. abort() is async — await the handle so
    // the old listener's socket is actually released before we rebind it
    // (otherwise the same port errors with "address already in use").
    let old = app.state::<McpServerState>().handle.lock().take();
    if let Some(h) = old {
        h.abort();
        let _ = h.await;
        // abort() drops the future, so the task's own exit-clear never runs —
        // clear the flag here explicitly.
        app.state::<McpServerState>()
            .alive
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    if !after.enabled {
        log::info!("MCP server stopped (disabled by settings)");
        *LAST_START_ERROR.lock() = None;
        return Ok(McpServerStatus::from_cfg(&after, false, None));
    }
    let res = start_server(app, after).await;
    if let Err(ref e) = res {
        *LAST_START_ERROR.lock() = Some(e.clone());
    } else {
        *LAST_START_ERROR.lock() = None;
    }
    res.map_err(crate::error::AppError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        StreamableHttpClientWorker,
    };
    use rmcp::{serve_client, ClientHandler};

    #[derive(Clone, Default)]
    struct TestClientHandler;
    impl ClientHandler for TestClientHandler {}

    /// End-to-end: start the real HTTP server on a mock app, connect with the
    /// same rmcp client stack the agent uses, and require a non-empty
    /// `tools/list`.
    #[cfg_attr(
        windows,
        ignore = "tauri::Builder::build() initializes a tao EventLoop, which Windows only \
                  allows on the process main thread — unreachable under the cargo test harness"
    )]
    #[tokio::test]
    async fn http_server_serves_tools_to_client() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let state = SettingsState::new();
        state.0.lock().mcp_server.api_key = "test-token".into();
        let app = tauri::Builder::default()
            .manage(state)
            .manage(McpServerState::new())
            .build(tauri::generate_context!())
            .expect("build app");
        let cfg = McpServerSettings {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            api_key: "test-token".into(),
            ..Default::default()
        };
        start_server(app.handle().clone(), cfg.clone())
            .await
            .expect("server should start");

        let mut config =
            StreamableHttpClientTransportConfig::with_uri(format!("http://127.0.0.1:{}/mcp", port));
        config = config.auth_header(cfg.api_key.clone());
        let http = reqwest_mcp::Client::builder()
            .no_proxy()
            .build()
            .expect("build http client");
        let transport = StreamableHttpClientTransport::<reqwest_mcp::Client>::spawn(
            StreamableHttpClientWorker::<reqwest_mcp::Client>::new(http, config),
        );
        let running = serve_client(TestClientHandler, transport)
            .await
            .expect("client handshake should succeed");
        let tools = running
            .list_all_tools()
            .await
            .expect("tools/list should succeed");
        assert!(tools.len() >= 40, "expected 40+ tools, got {}", tools.len());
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
            assert!(st.all_tools.iter().any(|t| t == name), "{name} stays in catalog");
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
            assert!(!is_loopback_host(host), "{host} must NOT count as local mode");
        }
    }

    /// The throttle is the only thing between a guessable-token attacker and
    /// the browser: free for the first few tries (a stale client config is a
    /// common, harmless cause), then growing, and never growing without bound.
    #[test]
    fn auth_backoff_is_free_then_doubles_and_caps() {
        use std::time::Duration;
        for n in 0..AUTH_FREE_ATTEMPTS {
            assert_eq!(auth_backoff(n), Duration::ZERO, "{n} failures must not lock out");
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
            assert!(auth_backoff(n + 1) >= auth_backoff(n), "backoff must not shrink at {n}");
        }
    }
}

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
    // Enabled without a token (e.g. upgraded from a pre-token version):
    // auto-generate and persist one, same as apply_mcp_server.
    if cfg.api_key.is_empty() {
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
    /// The tools actually exposed under the current `exposed_tools` config.
    pub tools: Vec<String>,
    /// The full tool catalog (for the settings UI's exposure checklist).
    pub all_tools: Vec<String>,
}

impl McpServerStatus {
    fn from_cfg(cfg: &McpServerSettings, running: bool, error: Option<String>) -> Self {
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
            tools: effective_tool_names(&cfg.exposed_tools),
            all_tools: tool_names().iter().map(|s| s.to_string()).collect(),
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

/// Bearer-token check for the MCP endpoint. Reads the current token from
/// settings on every request, so a token change takes effect on restart
/// (the whole server is restarted by `apply_mcp_server` anyway).
async fn auth_middleware(
    axum::extract::State(app): axum::extract::State<AppHandle>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::StatusCode;
    let token = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.api_key.clone())
        .unwrap_or_default();
    if token.is_empty() {
        // Enabled servers always get a token generated at apply/spawn time —
        // if the stored token is somehow empty anyway, deny rather than serve
        // an unauthenticated remote browser-control endpoint (its tools can
        // execute arbitrary JS / send OS-level keys).
        use axum::response::IntoResponse;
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
        next.run(req).await
    } else {
        use axum::response::IntoResponse;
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
    let expected = format!("Bearer {}", token);
    let (a, b) = (header.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Bind the listener and serve the MCP endpoint on the given port. Stores the
/// task handle in `McpServerState` so `apply_mcp_server` can stop it later.
async fn start_server(app: AppHandle, cfg: McpServerSettings) -> Result<McpServerStatus, String> {
    let bind = format!("{}:{}", cfg.host, cfg.port);
    // The endpoint can execute arbitrary JS in tabs and inject OS-level keys —
    // binding beyond loopback exposes it to the LAN. Warn loudly (don't
    // refuse: an explicit 0.0.0.0 with a token is a legitimate LAN setup).
    let host_lc = cfg.host.trim().to_ascii_lowercase();
    let is_loopback = host_lc == "localhost"
        || host_lc == "::1"
        || host_lc == "[::1]"
        || host_lc.starts_with("127.");
    if !is_loopback {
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
        // 很常见，关闭空闲超时：会话只在客户端显式关闭或服务重启时终结。
        // 代价是异常退出（未发 DELETE）的客户端会留下少量会话——本地单用户
        // 场景可忽略。
        let mut session_manager = LocalSessionManager::default();
        session_manager.session_config.keep_alive = None;
        let service = StreamableHttpService::new(
            move || Ok(BrowserMcp::new(app3.clone())),
            session_manager.into(),
            config,
        );
        let router = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(axum::middleware::from_fn_with_state(app2, auth_middleware));
        if let Err(e) = axum::serve(listener, router).await {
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
    if !settings.enabled {
        log::info!("MCP server stopped (disabled by settings)");
        *LAST_START_ERROR.lock() = None;
        return Ok(McpServerStatus::from_cfg(&settings, false, None));
    }
    let res = start_server(app, settings).await;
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
        config = config.auth_header(format!("Bearer {}", cfg.api_key));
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
}

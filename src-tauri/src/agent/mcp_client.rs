//! MCP client — the agent's MCP 操作模式.
//!
//! The browser already runs an MCP *server* (mcp.rs) that external AI clients
//! use to control it. This module is the reverse: it connects as an MCP
//! *client* to user-configured external servers (web search, fetch, …) and
//! merges their tools into the agent's tool set, namespaced as
//! `mcp_<server>_<tool>` so multiple servers never collide and the LLM can
//! tell where each tool comes from.
//!
//! Connections are established lazily (on MCP mode start / test) and cached
//! in Tauri state for the app's lifetime; editing a server's config in
//! settings reconnects on the next use.

use std::collections::HashMap;

use rmcp::model::{CallToolRequestParams, CallToolResponse, ContentBlock};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig, StreamableHttpClientWorker,
};
use rmcp::{ClientHandler, serve_client};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::llm::provider::{Tool, ToolFunction};
use crate::storage::config::{McpServerConfig, mcp_servers};

/// Prefix of every merged MCP tool name: `mcp_<server>_<tool>`.
pub const MCP_TOOL_PREFIX: &str = "mcp_";

/// Minimal client-side handler: the client only *calls* tools, it answers no
/// requests from the server.
#[derive(Clone, Default)]
struct McpClientHandler;

impl ClientHandler for McpClientHandler {}

/// One live connection to an external MCP server. Held in state so the
/// transport keeps running (dropping it closes the connection).
struct McpConnection {
    running: RunningService<RoleClient, McpClientHandler>,
    /// The server's config at connect time; reconnect if it changed.
    url: String,
    api_key: String,
    /// Tools as advertised by the server (original, unprefixed names).
    tools: Vec<rmcp::model::Tool>,
}

/// Registry of live MCP client connections (Tauri state).
#[derive(Default)]
pub struct McpClientState(tokio::sync::Mutex<HashMap<String, McpConnection>>);

/// Install the state in the app.
pub fn register(app: &AppHandle) {
    // reqwest-mcp is built with `rustls-no-provider`; install a crypto provider
    // once before any client gets constructed (re-import is harmless).
    let _ = rustls::crypto::ring::default_provider().install_default();
    app.manage(McpClientState::default());
}

/// Connect to a server and cache the connection under its settings id.
pub async fn ensure_connected(app: &AppHandle) -> Result<(), String> {
    let servers = mcp_servers(app);
    let state = app.state::<McpClientState>();
    // Evict registry entries whose server no longer exists in settings (the
    // user removed it) — otherwise its tools keep being advertised and called
    // against a configuration that's gone.
    {
        let mut guard = state.0.lock().await;
        let ids: std::collections::HashSet<&str> =
            servers.iter().map(|(id, _)| id.as_str()).collect();
        guard.retain(|id, _| ids.contains(id.as_str()));
    }
    let mut errors = Vec::new();
    for (id, cfg) in servers {
        let stale = {
            let guard = state.0.lock().await;
            match guard.get(&id) {
                Some(conn) => conn.url != cfg.url || conn.api_key != cfg.api_key,
                None => true,
            }
        };
        if !stale {
            continue;
        }
        match connect(&cfg).await {
            Ok(conn) => {
                state.0.lock().await.insert(id.clone(), conn);
            }
            Err(e) => {
                // Reconnect failed (config changed, or first connect): drop
                // the previous connection too, so the registry stops
                // advertising tools for a server we can't reach. The next
                // ensure_connected retries from scratch.
                state.0.lock().await.remove(&id);
                errors.push(e);
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

/// Number of servers currently connected (0 when none configured).
pub async fn connected_count(app: &AppHandle) -> usize {
    app.state::<McpClientState>().0.lock().await.len()
}

/// All merged MCP tools as LLM tool schemas (names prefixed). Callers should
/// have run [`ensure_connected`] first.
pub async fn tool_schemas(app: &AppHandle) -> Vec<Tool> {
    let Some(state) = app.try_state::<McpClientState>() else {
        return vec![];
    };
    let mut out = Vec::new();
    let guard = state.0.lock().await;
    let slugs = slug_assignments(&guard.keys().cloned().collect::<Vec<_>>());
    for (id, conn) in guard.iter() {
        let prefix = format!("{}{}_", MCP_TOOL_PREFIX, slugs[id]);
        for t in &conn.tools {
            out.push(Tool {
                kind: "function".into(),
                function: ToolFunction {
                    name: format!("{}{}", prefix, t.name),
                    description: t
                        .description
                        .as_deref()
                        .unwrap_or("(no description)")
                        .into(),
                    parameters: serde_json::Value::Object((*t.input_schema).clone()),
                },
            });
        }
    }
    out
}

/// Deterministic, collision-free id→slug assignment over the CURRENT set of
/// connected servers. Both `tool_schemas` (name generation) and `call_tool`
/// (name resolution) rebuild this map from the same registry contents, so the
/// names always agree even though nothing is persisted. Without it, two ids
/// that sanitize identically (`web-search` vs `web_search`) used to produce
/// DUPLICATE tool names (an OpenAI 400) and nondeterministic routing.
fn slug_assignments(ids: &[String]) -> std::collections::HashMap<String, String> {
    let mut sorted: Vec<&String> = ids.iter().collect();
    sorted.sort();
    let mut taken = std::collections::HashSet::new();
    let mut out = std::collections::HashMap::new();
    for (idx, id) in sorted.into_iter().enumerate() {
        let base = slug_of(id);
        // Bound the FIRST assignment too: a long id used to keep its full
        // slug until a collision was detected.
        let mut slug = if base.len() > 60 {
            base[..60].to_string()
        } else {
            base.clone()
        };
        let mut attempt = 0u32;
        // Bounded retry. The old loop recomputed the SAME truncated slug when
        // the suffix was cut off by the 60-char cap, spinning forever while
        // holding the MCP registry lock (every MCP call then hung). The
        // suffix is now kept inside the cap, and a unique-by-index fallback
        // guarantees termination.
        while taken.contains(&slug) {
            attempt += 1;
            let mut h = 0u64;
            for b in id.bytes() {
                h = h.wrapping_mul(31).wrapping_add(b as u64);
            }
            let suffix = if attempt > 2_000 {
                format!("_{}", idx)
            } else {
                format!("{:x}_{}", h % 997, attempt)
            };
            let keep = 60usize.saturating_sub(suffix.len());
            // slug_of output is ASCII (every non-alnum char became '_').
            slug = format!("{}{}", &base[..base.len().min(keep)], suffix);
            if attempt > 2_001 {
                break; // unreachable: idx is unique per server
            }
        }
        taken.insert(slug.clone());
        out.insert(id.clone(), slug);
    }
    out
}

/// Sanitize a server id into a slug usable inside a tool name.
fn slug_of(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out = "srv".into();
    }
    out
}

/// Execute a `mcp_<server>_<tool>` call and render the result as text.
pub async fn call_tool(
    app: &AppHandle,
    full_name: &str,
    args: serde_json::Value,
) -> Result<String, String> {
    // Resolve the full name against the registry of live connections: match
    // `mcp_<slug(id)>_` plus an exact advertised tool name (tool names may
    // themselves contain underscores, so the split is done by lookup, not by
    // string position). The slug map is rebuilt exactly like tool_schemas
    // does, so a collision-free name can only resolve to its own server.
    let state = app.state::<McpClientState>();
    let (tool_name, running) = {
        let guard = state.0.lock().await;
        let slugs = slug_assignments(&guard.keys().cloned().collect::<Vec<_>>());
        let mut target: Option<(String, String)> = None;
        for (id, conn) in guard.iter() {
            let prefix = format!("{}{}_", MCP_TOOL_PREFIX, slugs[id]);
            if let Some(rest) = full_name.strip_prefix(&prefix) {
                if conn.tools.iter().any(|t| t.name == rest) {
                    target = Some((id.clone(), rest.to_string()));
                    break;
                }
            }
        }
        let (id, tool_name) = target
            .ok_or_else(|| format!("未知的 MCP 工具: {}", full_name))?;
        // Clone the running handle and DROP the registry lock before awaiting:
        // holding it across the network round-trip serialized EVERY MCP tool
        // call in the app (including calls to unrelated servers).
        let running = guard.get(&id).expect("resolved from registry").running.clone();
        (tool_name, running)
    };
    let params = match args {
        serde_json::Value::Object(map) => {
            CallToolRequestParams::new(tool_name.clone()).with_arguments(map)
        }
        _ => CallToolRequestParams::new(tool_name),
    };
    // A hung server must not stall the agent run forever — same rationale as
    // the curl tool's 30s cap (60s here: MCP servers may chain slow calls).
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        running.call_tool_once(params),
    )
    .await
    .map_err(|_| format!("调用 {} 超时（60s）", full_name))?
    .map_err(|e| format!("调用 {} 失败: {}", full_name, e))?;
    match resp {
        CallToolResponse::Complete(result) => Ok(render_call_result(&result)),
        CallToolResponse::InputRequired(_) => {
            Err(format!("{} 需要额外输入（不支持的交互式工具）", full_name))
        }
        CallToolResponse::Task(_) => Err(format!("{} 返回了异步任务（暂不支持）", full_name)),
        _ => Err(format!("{} 返回了未知结果类型", full_name)),
    }
}

/// Test-connect to a server (used by the settings UI). Does not persist or
/// cache the connection.
#[tauri::command]
pub async fn test_mcp_server(params: TestMcpParams) -> TestMcpResult {
    let cfg = McpServerConfig {
        name: params.name,
        url: params.url,
        api_key: params.api_key,
    };
    match connect(&cfg).await {
        Ok(conn) => TestMcpResult {
            ok: true,
            tools: conn.tools.iter().map(|t| t.name.to_string()).collect(),
            error: None,
        },
        Err(e) => TestMcpResult { ok: false, tools: vec![], error: Some(e) },
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestMcpParams {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub api_key: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestMcpResult {
    pub ok: bool,
    /// Tool names the server exposes, on success.
    pub tools: Vec<String>,
    pub error: Option<String>,
}

// --- internals ---------------------------------------------------------------

/// Whether a URL targets the local machine. Loopback requests must never go
/// through an HTTP proxy (they'd be refused or routed elsewhere).
pub(crate) fn is_loopback_url(url: &str) -> bool {
    url.parse::<reqwest_mcp::Url>()
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "localhost" || h.starts_with("127.") || h == "::1" || h == "[::1]")
}

/// Connect, with a hard timeout: a server that accepts TCP but never completes
/// the MCP handshake (or hangs listing tools) used to block `ensure_connected`
/// forever — freezing the chat UI / the settings test dialog with no error.
async fn connect(cfg: &McpServerConfig) -> Result<McpConnection, String> {
    tokio::time::timeout(std::time::Duration::from_secs(30), connect_inner(cfg))
        .await
        .map_err(|_| format!("连接 MCP 服务器「{}」({}) 超时（30s）", cfg.name, cfg.url))?
}

async fn connect_inner(cfg: &McpServerConfig) -> Result<McpConnection, String> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(cfg.url.clone());
    if !cfg.api_key.is_empty() {
        config = config.auth_header(format!("Bearer {}", cfg.api_key));
    }
    let mut client_builder = reqwest_mcp::Client::builder();
    if is_loopback_url(&cfg.url) {
        client_builder = client_builder.no_proxy();
    }
    let client = client_builder
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败: {}", e))?;
    let transport = StreamableHttpClientTransport::<reqwest_mcp::Client>::spawn(
        StreamableHttpClientWorker::<reqwest_mcp::Client>::new(client, config),
    );
    let running = serve_client(McpClientHandler, transport)
        .await
        .map_err(|e| format!("连接 MCP 服务器「{}」({}) 失败: {}", cfg.name, cfg.url, e))?;
    let tools = running
        .list_all_tools()
        .await
        .map_err(|e| format!("列出「{}」的工具失败: {}", cfg.name, e))?;
    log::info!("MCP client connected to {}: {} tools", cfg.name, tools.len());
    Ok(McpConnection {
        running,
        url: cfg.url.clone(),
        api_key: cfg.api_key.clone(),
        tools,
    })
}

/// Flatten a tool result's content blocks into text the LLM can read.
fn render_call_result(result: &rmcp::model::CallToolResult) -> String {
    let mut parts = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(t) => parts.push(t.text.clone()),
            ContentBlock::Image(img) => parts.push(format!(
                "[图片: {} ({}), base64 已省略]",
                img.data.len(),
                img.mime_type
            )),
            _ => parts.push("[其它内容块]".into()),
        }
    }
    if let Some(st) = &result.structured_content {
        if !st.is_null() {
            parts.push(st.to_string());
        }
    }
    let mut text = parts.join("\n");
    if result.is_error == Some(true) {
        text = format!("MCP 工具返回错误: {}", text);
    }
    if text.len() > 12000 {
        // `String::truncate` panics on a non-char boundary — cut safely.
        text = format!("{}\n…(结果已截断)", crate::truncate_utf8(&text, 12000));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::slug_assignments;

    #[test]
    fn colliding_and_overlong_ids_get_distinct_bounded_slugs() {
        let ids = vec![
            "web-search".to_string(),
            "web_search".to_string(),
            "web.search".to_string(),
            "a".repeat(120),
            format!("{}b", "a".repeat(119)),
            "srv".to_string(),
        ];
        let map = slug_assignments(&ids);
        let mut seen = std::collections::HashSet::new();
        for id in &ids {
            let slug = map.get(id).expect("every id mapped");
            // The old loop could recompute the same slug forever when the
            // 60-char cap cut the disambiguator off (holding the registry lock).
            assert!(slug.len() <= 60, "slug over 60 chars: {slug}");
            assert!(seen.insert(slug.clone()), "duplicate slug {slug}");
        }
        // Deterministic: schemas and call_tool rebuild this map independently
        // and must agree.
        assert_eq!(map, slug_assignments(&ids));
    }
}

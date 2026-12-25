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

use rmcp::model::{CallToolRequestParams, CallToolResponse, ContentBlock, PaginatedRequestParams};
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
pub struct McpClientState {
    conns: tokio::sync::Mutex<HashMap<String, McpConnection>>,
    /// Single-flight gate: two concurrent ensure_connected calls used to race
    /// (both connecting / one failing and removing the other's healthy entry).
    ensure: tokio::sync::Mutex<()>,
}

/// External tools the user has explicitly approved once in this session.
/// Third-party servers can ship tools with arbitrary side effects (mail, file
/// writes, running shell commands) and untrusted descriptions; in Auto mode
/// they used to run with no confirmation at all. First use of each external
/// tool now asks, and a HUMAN approval is remembered for the session under
/// an endpoint-bound approval key ([`approval_key_for_target`]), never a bare
/// wire name. Only human verdicts are stored — sessionAutoAllow verdicts are
/// temporary and must not outlive the auto-allow session.
static APPROVED_MCP_TOOLS: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashSet::new()));

/// Fingerprint of the external server configs at the last `ensure_connected`
/// pass. When server settings change (add/remove/edit url/key) previously
/// cached first-use approvals are dropped too, so an edited server never
/// inherits approvals from an earlier configuration.
static MCP_APPROVAL_CONFIG_FP: std::sync::LazyLock<parking_lot::Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));

/// Pure approval-cache key binding a tool to `(endpoint URL, settings server
/// id, REAL remote tool name)` — NOT the wire name, whose collision slug can be
/// re-minted when the connected server/tool set changes (M16). JSON tuple
/// avoids any delimiter ambiguity.
pub(crate) fn approval_key_for_target(server_url: &str, server_id: &str, tool_name: &str) -> String {
    serde_json::to_string(&(server_url.trim(), server_id, tool_name)).unwrap_or_default()
}

/// Approval-cache key for a `mcp_…` wire name resolved against the CURRENT
/// live connection table. Returns `None` when not currently resolvable: caller
/// then prompts and does NOT cache (fail closed rather than keying a guess).
pub(crate) async fn approval_key(app: &AppHandle, wire_name: &str) -> Option<String> {
    if let Some(state) = app.try_state::<McpClientState>() {
        let guard = state.conns.lock().await;
        let table = merged_names(&registry_snapshot(&guard));
        if let Some(target) = resolve_merged_name(&table, wire_name) {
            if let Some(conn) = guard.get(&target.server) {
                return Some(approval_key_for_target(&conn.url, &target.server, &target.tool));
            }
        }
    }
    None
}

pub(crate) fn is_tool_approved(key: &str) -> bool {
    APPROVED_MCP_TOOLS.lock().contains(key)
}

pub(crate) fn approve_tool(key: &str) {
    APPROVED_MCP_TOOLS.lock().insert(key.to_string());
}

/// Drop all cached first-use approvals (called when external MCP server
/// configurations change).
pub(crate) fn clear_tool_approvals() {
    APPROVED_MCP_TOOLS.lock().clear();
}

/// Stable fingerprint of `(id, url, api_key)` across all configured external
/// servers, independent of input order.
fn external_servers_fingerprint(servers: &[(String, McpServerConfig)]) -> String {
    let mut rows: Vec<(&str, &str, &str)> = servers
        .iter()
        .map(|(id, c)| (id.as_str(), c.url.as_str(), c.api_key.as_str()))
        .collect();
    rows.sort();
    rows.into_iter()
        .map(|(id, url, key)| format!("{}\0{}\0{}\n", id, url, key))
        .collect()
}

/// Clear first-use approvals if the external server configuration changed
/// since the previous pass (in addition to URL-keyed entries and the explicit
/// clear in `storage::config` when settings are saved).
fn invalidate_approvals_if_config_changed(servers: &[(String, McpServerConfig)]) {
    let fp = external_servers_fingerprint(servers);
    let mut guard = MCP_APPROVAL_CONFIG_FP.lock();
    if guard.as_deref() != Some(fp.as_str()) {
        clear_tool_approvals();
        *guard = Some(fp);
    }
}

/// Install the state in the app.
pub fn register(app: &AppHandle) {
    // reqwest-mcp is built with `rustls-no-provider`; install a crypto provider
    // once before any client gets constructed (re-import is harmless).
    let _ = rustls::crypto::ring::default_provider().install_default();
    app.manage(McpClientState::default());
}

/// Connect to every configured server that needs it, in parallel, and cache
/// the connections under their settings ids.
///
/// Returns `Ok(warnings)` when at least one server is healthy (warnings name
/// the servers that failed, so one broken server does not disable the whole
/// MCP mode); `Err` only when NO server could be connected (or there are none).
pub async fn ensure_connected(app: &AppHandle) -> Result<Vec<String>, String> {
    let servers = mcp_servers(app);
    invalidate_approvals_if_config_changed(&servers);
    let state = app.state::<McpClientState>();
    // Serialize whole reconnect passes so concurrent turns cannot both connect
    // the same server and overwrite/remove each other's entries.
    let _ensure_guard = state.ensure.lock().await;
    // Evict registry entries whose server no longer exists in settings (the
    // user removed it) — otherwise its tools keep being advertised and called
    // against a configuration that's gone.
    let mut stale: Vec<(String, McpServerConfig)> = Vec::new();
    {
        let mut guard = state.conns.lock().await;
        let ids: std::collections::HashSet<&str> =
            servers.iter().map(|(id, _)| id.as_str()).collect();
        guard.retain(|id, _| ids.contains(id.as_str()));
        for (id, cfg) in &servers {
            // A dead transport counts as stale: an external server that
            // restarted (or an HTTP session the server recycled) used to
            // keep its entry forever — its tools stayed in the model's tool
            // list and every call failed until the app was restarted.
            let is_stale = match guard.get(id) {
                Some(conn) => {
                    conn.url != cfg.url
                        || conn.api_key != cfg.api_key
                        || conn.running.is_transport_closed()
                }
                None => true,
            };
            if is_stale {
                stale.push((id.clone(), cfg.clone()));
            }
        }
    }
    if stale.is_empty() {
        let healthy = state.conns.lock().await.len();
        return if healthy > 0 || servers.is_empty() {
            Ok(Vec::new())
        } else {
            Err("没有可用的 MCP 服务器连接".into())
        };
    }
    // Parallel connect: sequential 30s timeouts added up to 30s × N with no
    // way to cancel; one round now bounds the wait at ~30s total.
    let results = futures_util::future::join_all(stale.into_iter().map(|(id, cfg)| async move {
        let res = connect(&cfg).await;
        (id, res)
    }))
    .await;
    let mut errors = Vec::new();
    for (id, res) in results {
        match res {
            Ok(conn) => {
                state.conns.lock().await.insert(id, conn);
            }
            Err(e) => {
                // Reconnect failed (config changed, or first connect): drop
                // the previous connection too, so the registry stops
                // advertising tools for a server we can't reach. The next
                // ensure_connected retries from scratch.
                state.conns.lock().await.remove(&id);
                errors.push(e);
            }
        }
    }
    let healthy = state.conns.lock().await.len();
    if healthy == 0 {
        Err(if errors.is_empty() {
            "没有可用的 MCP 服务器连接".into()
        } else {
            errors.join("\n")
        })
    } else {
        Ok(errors)
    }
}

/// Number of servers currently connected (0 when none configured).
pub async fn connected_count(app: &AppHandle) -> usize {
    app.state::<McpClientState>().conns.lock().await.len()
}

/// All merged MCP tools as LLM tool schemas, under their wire names (see
/// [`merged_names`]). Callers should have run [`ensure_connected`] first.
pub async fn tool_schemas(app: &AppHandle) -> Vec<Tool> {
    let Some(state) = app.try_state::<McpClientState>() else {
        return vec![];
    };
    let guard = state.conns.lock().await;
    // Bound what external servers can inject into EVERY model request: a
    // runaway/generated server used to add hundreds of tools and unbounded
    // descriptions (or one giant schema), blowing the provider's tool-count /
    // context limits and failing every round.
    const MAX_EXTERNAL_TOOLS: usize = 200;
    const MAX_DESCRIPTION_CHARS: usize = 4000;
    const MAX_SCHEMA_CHARS: usize = 64 * 1024;
    let (selected, dropped) =
        fair_select_tools(merged_names(&registry_snapshot(&guard)), MAX_EXTERNAL_TOOLS);
    if !dropped.is_empty() {
        let detail = dropped
            .iter()
            .map(|(id, n)| format!("server '{}' dropped {} tool(s)", id, n))
            .collect::<Vec<_>>()
            .join(", ");
        log::warn!(
            "external MCP tools exceed the {}-tool cap; truncating fairly across servers ({})",
            MAX_EXTERNAL_TOOLS,
            detail
        );
    }
    selected
        .into_iter()
        .map(|merged| {
            let conn = guard
                .get(&merged.server)
                .expect("the name table is built from this registry");
            let tool = conn
                .tools
                .iter()
                .find(|t| t.name == merged.tool)
                .expect("the name table lists advertised tools only");
            let raw_description = tool.description.as_deref().unwrap_or("(no description)");
            let description = if raw_description.chars().count() > MAX_DESCRIPTION_CHARS {
                format!(
                    "{}…(description truncated)",
                    crate::truncate_utf8(raw_description, MAX_DESCRIPTION_CHARS)
                )
            } else {
                raw_description.to_string()
            };
            let mut parameters = normalize_input_schema(&tool.input_schema);
            if serde_json::to_string(&parameters)
                .map(|s| s.len() > MAX_SCHEMA_CHARS)
                .unwrap_or(true)
            {
                // Pathologically large schema: keep the tool callable with an
                // open object schema rather than sending a schema that makes
                // the whole tool list unusable.
                parameters = serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": {}
                });
            }
            Tool {
                kind: "function".into(),
                function: ToolFunction {
                    name: merged.name,
                    description,
                    parameters,
                },
            }
        })
        .collect()
}

/// Normalize an external tool's JSON Schema into something OpenAI-compatible
/// providers always accept: the root must be an object with `type: "object"`,
/// and boolean sub-schemas (`"items": true`, `"additionalProperties": true`,
/// boolean property schemas — common from Python/TS MCP SDKs) are replaced by
/// empty schema objects. A single boolean sub-schema used to make strict
/// providers reject the ENTIRE tool list for the run.
fn normalize_input_schema(schema: &serde_json::Map<String, serde_json::Value>) -> serde_json::Value {
    let mut root = serde_json::Value::Object(schema.clone());
    normalize_schema_node(&mut root, 0);
    if let Some(obj) = root.as_object_mut() {
        // Only `"object"` is a usable root for a function's parameters: a
        // `string` / `array` root left in place beside the `properties` added
        // below is the contradiction strict providers reject the list for.
        if obj.get("type").and_then(|t| t.as_str()) != Some("object") {
            obj.insert("type".into(), serde_json::json!("object"));
        }
        if !obj.contains_key("properties") && !obj.contains_key("$ref") {
            obj.insert("properties".into(), serde_json::json!({}));
        }
    } else {
        root = serde_json::json!({ "type": "object", "properties": {} });
    }
    root
}

fn normalize_schema_node(v: &mut serde_json::Value, depth: usize) {
    const MAX_DEPTH: usize = 16;
    if depth > MAX_DEPTH {
        *v = serde_json::json!({});
        return;
    }
    match v {
        serde_json::Value::Object(map) => {
            for key in ["properties", "patternProperties", "$defs", "definitions"] {
                if let Some(serde_json::Value::Object(children)) = map.get_mut(key) {
                    for child in children.values_mut() {
                        if child.is_boolean() {
                            *child = serde_json::json!({});
                        } else {
                            normalize_schema_node(child, depth + 1);
                        }
                    }
                }
            }
            for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
                if let Some(serde_json::Value::Array(items)) = map.get_mut(key) {
                    for item in items.iter_mut() {
                        if item.is_boolean() {
                            *item = serde_json::json!({});
                        } else {
                            normalize_schema_node(item, depth + 1);
                        }
                    }
                }
            }
            for key in ["items", "additionalProperties", "contains", "not", "if", "then", "else"] {
                if let Some(entry) = map.get_mut(key) {
                    match entry {
                        serde_json::Value::Bool(b) => {
                            // `additionalProperties: false` is the one boolean form
                            // strict providers understand and rely on; true and all
                            // other boolean sub-schemas become `{}`.
                            if key != "additionalProperties" || *b {
                                *entry = serde_json::json!({});
                            }
                        }
                        other => normalize_schema_node(other, depth + 1),
                    }
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                if item.is_boolean() {
                    *item = serde_json::json!({});
                } else {
                    normalize_schema_node(item, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// The registry's contents as the name table's input: `(server id, its
/// advertised tool names)`, servers sorted by id so the table is
/// deterministic however the HashMap iterates.
fn registry_snapshot(reg: &HashMap<String, McpConnection>) -> Vec<(String, Vec<String>)> {
    let mut servers: Vec<(String, Vec<String>)> = reg
        .iter()
        .map(|(id, conn)| {
            (
                id.clone(),
                conn.tools.iter().map(|t| t.name.to_string()).collect(),
            )
        })
        .collect();
    servers.sort_by(|a, b| a.0.cmp(&b.0));
    servers
}

/// Longest tool name OpenAI-compatible providers accept; beyond it the whole
/// request is rejected (the allowed alphabet is `[A-Za-z0-9_-]`).
const MAX_TOOL_NAME_LEN: usize = 64;

/// One external tool's wire identity: the settings id of the server that
/// advertises it, its name on that server, and the unique provider-safe name
/// the model sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedTool {
    pub server: String,
    pub tool: String,
    pub name: String,
}

/// Build the wire-name table for the given servers — the ONE place a
/// `mcp_<server>_<tool>` name is minted. `tool_schemas` and `call_tool` both
/// rebuild it from the same registry contents, so a name the model was
/// offered can only resolve back to its own server and tool.
///
/// The table guarantees three things `mcp_<slug>_<tool>` alone did not:
/// - **unique across ALL servers**: slugs are unique, but
///   `mcp_<a>_<b_c>` and `mcp_<a_b>_<c>` are the same string — two servers
///   could advertise the same name (a duplicate-tool 400, and the old
///   prefix-strip resolution routed the call to whichever server the HashMap
///   happened to yield first);
/// - **within the 64-char provider limit** (overlong names are cut and get a
///   short stable hash);
/// - **only `[A-Za-z0-9_-]`** (a `.` or a space in a server's tool name used
///   to fail the whole request).
fn merged_names(servers: &[(String, Vec<String>)]) -> Vec<MergedTool> {
    let ids: Vec<String> = servers.iter().map(|(id, _)| id.clone()).collect();
    let slugs = slug_assignments(&ids);
    // Input order is part of the contract (sorted ids, advertised tool
    // order) — re-sort defensively so a caller cannot make it random.
    let mut ordered: Vec<&(String, Vec<String>)> = servers.iter().collect();
    ordered.sort_by(|a, b| a.0.cmp(&b.0));
    let mut taken = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (id, tools) in ordered {
        let prefix = format!("{}{}_", MCP_TOOL_PREFIX, slugs[id.as_str()]);
        for tool in tools {
            let base = format!("{}{}", prefix, sanitize_tool_name(tool));
            let hash = name_hash(&format!("{id}\0{tool}"));
            out.push(MergedTool {
                server: id.clone(),
                tool: tool.clone(),
                name: unique_name(base, &hash, &mut taken),
            });
        }
    }
    out
}

/// Resolve the exact wire name a model called back to its server + tool.
/// Exact equality only: one name being a prefix of another (a server whose
/// id ends like another's `id + "_" + tool-head`) must not make it match.
fn resolve_merged_name<'a>(table: &'a [MergedTool], full_name: &str) -> Option<&'a MergedTool> {
    table.iter().find(|m| m.name == full_name)
}

/// Fairly select up to `max` tools from the full `merged_names` table (which
/// is ordered by sorted server id, then advertised tool order).
///
/// Round-robin across servers — slot 0 of every server, then slot 1 of every
/// server, … — so a first-sorted server with >= `max` tools can no longer
/// starve every other server (plain `.take(max)` used to do exactly that).
/// The chosen subset keeps its deterministic round-robin order, and wire
/// names are NOT re-minted here so `call_tool`'s full-table lookup still
/// resolves every name identically. Returns the kept tools and per-server
/// dropped counts (`(server id, dropped)` for servers that lost tools).
fn fair_select_tools(
    merged: Vec<MergedTool>,
    max: usize,
) -> (Vec<MergedTool>, Vec<(String, usize)>) {
    let mut order: Vec<String> = Vec::new();
    let mut buckets: Vec<std::collections::VecDeque<MergedTool>> = Vec::new();
    let mut index_of: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for m in merged {
        let idx = match index_of.get(&m.server) {
            Some(&i) => i,
            None => {
                let i = buckets.len();
                index_of.insert(m.server.clone(), i);
                order.push(m.server.clone());
                buckets.push(std::collections::VecDeque::new());
                i
            }
        };
        buckets[idx].push_back(m);
    }
    let mut kept = Vec::with_capacity(max.min(order.len().max(1)));
    'slots: for _slot in 0.. {
        let mut any = false;
        for bucket in &mut buckets {
            if kept.len() >= max {
                break 'slots;
            }
            if let Some(m) = bucket.pop_front() {
                any = true;
                kept.push(m);
            }
        }
        if !any {
            break;
        }
    }
    let dropped: Vec<(String, usize)> = order
        .into_iter()
        .zip(buckets.iter())
        .filter_map(|(id, b)| {
            let n = b.len();
            (n > 0).then_some((id, n))
        })
        .collect();
    (kept, dropped)
}

/// Keep only the characters providers allow in a tool name; everything else
/// (`.`, spaces, CJK…) becomes `_`.
fn sanitize_tool_name(tool: &str) -> String {
    tool.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Stable, dependency-free 64-bit FNV-1a, folded to 6 hex chars (bits
/// 24..48 — well mixed even for short names). Deliberately NOT
/// `DefaultHasher`: its output may change between Rust versions, and wire
/// names are persisted in chat history and the user's whitelist, so they must
/// resolve to the same server/tool after an upgrade. Not cryptographic — the
/// `taken` set in [`unique_name`] guarantees uniqueness whatever it returns.
fn name_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:06x}", (h >> 24) & 0x00ff_ffff)
}

/// `base` when it fits the length cap and is untaken; otherwise the stem cut
/// to fit plus `_<hash>` (and a counter on a hash clash). The `taken` set is
/// what makes the result unique — the hash only keeps it readable.
fn unique_name(base: String, hash: &str, taken: &mut std::collections::HashSet<String>) -> String {
    let mut candidate = base.clone();
    let mut attempt = 0u32;
    // `||` short-circuits: an overlong candidate is never inserted.
    while candidate.len() > MAX_TOOL_NAME_LEN || !taken.insert(candidate.clone()) {
        attempt += 1;
        let suffix = if attempt == 1 {
            hash.to_string()
        } else {
            format!("{hash}{attempt}")
        };
        let keep = MAX_TOOL_NAME_LEN - 1 - suffix.len();
        candidate = format!("{}_{}", &base[..base.len().min(keep)], suffix);
    }
    candidate
}

/// Deterministic, collision-free id→slug assignment over the CURRENT set of
/// connected servers. `merged_names` (the one place wire names are minted,
/// for both `tool_schemas` and `call_tool`) rebuilds this map from the same
/// registry contents, so the names always agree even though nothing is
/// persisted. Without it, two ids that sanitize identically (`web-search` vs
/// `web_search`) used to produce DUPLICATE tool names (an OpenAI 400) and
/// nondeterministic routing. Slugs are unique among SERVERS; uniqueness of
/// the full `mcp_<slug>_<tool>` name is the name table's job.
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
    // Resolve the exact wire name through the same table `tool_schemas` built
    // the names from (see `merged_names`), so the call reaches the server
    // and tool the name was minted for.
    let state = app.state::<McpClientState>();
    let (tool_name, running) = {
        let guard = state.conns.lock().await;
        let snapshot = registry_snapshot(&guard);
        let table = merged_names(&snapshot);
        let target = resolve_merged_name(&table, full_name)
            .ok_or_else(|| format!("未知的 MCP 工具: {}", full_name))?;
        // Clone the running handle and DROP the registry lock before awaiting:
        // holding it across the network round-trip serialized EVERY MCP tool
        // call in the app (including calls to unrelated servers).
        let running = guard
            .get(&target.server)
            .expect("resolved from registry")
            .running
            .clone();
        (target.tool.clone(), running)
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
    .map_err(|e| {
        format!(
            "调用 {} 失败: {}",
            full_name,
            truncate_tool_error(crate::llm::openai::redact_urls(&e.to_string()))
        )
    })?;
    match resp {
        CallToolResponse::Complete(result) => {
            let text = render_call_result(&result);
            // MCP `isError: true` is the protocol's failed-tool result. It used
            // to be wrapped in Ok(...) with a prefix, so the chat UI painted a
            // green success chip and callers read it as success. Propagate it
            // as an Err so every consumer marks the step failed while the
            // model still receives the error text.
            if result.is_error == Some(true) {
                Err(text)
            } else {
                Ok(text)
            }
        }
        CallToolResponse::InputRequired(_) => {
            Err(format!("{} 需要额外输入（不支持的交互式工具）", full_name))
        }
        CallToolResponse::Task(_) => Err(format!("{} 返回了异步任务（暂不支持）", full_name)),
        _ => Err(format!("{} 返回了未知结果类型", full_name)),
    }
}

/// Test-connect to a server (used by the settings UI). Does not persist or
/// cache the connection.
///
/// The settings UI only ever sees the scrubbed key sentinel ("••••••") — a
/// test on an already-saved server must resolve it back to the stored key by
/// the server's settings `id`, otherwise the handshake goes out WITH the
/// sentinel and fails auth (same contract as `test_provider`). Before the
/// `id` parameter existed every re-test of a saved server failed.
#[tauri::command]
pub async fn test_mcp_server(app: AppHandle, params: TestMcpParams) -> TestMcpResult {
    // The scrubbed sentinel may only be resolved back to the stored secret for
    // the endpoint it was saved for: a test must never ship a saved key to a
    // URL the caller changed.
    if params.api_key == crate::storage::KEY_SENTINEL {
        let stored = params.id.as_deref().and_then(|id| {
            crate::storage::mcp_servers(&app)
                .into_iter()
                .find(|(sid, _)| sid == id)
                .map(|(_, cfg)| cfg)
        });
        match stored {
            Some(server) if server.url.trim() != params.url.trim() => {
                return TestMcpResult {
                    ok: false,
                    tools: vec![],
                    error: Some(
                        "API Key 已打码，不能发往与已保存服务器不同的 URL：请重新输入密钥后再测试。"
                            .into(),
                    ),
                };
            }
            None => {
                return TestMcpResult {
                    ok: false,
                    tools: vec![],
                    error: Some(
                        "API Key 已打码，无法直接测试：请重新输入密钥并保存后再试。".into(),
                    ),
                };
            }
            Some(_) => {}
        }
    }
    let key = resolve_test_key(&params.api_key, params.id.as_deref(), |id| {
        crate::storage::mcp_servers(&app)
            .into_iter()
            .find(|(sid, _)| sid == id)
            .map(|(_, cfg)| cfg.api_key)
    });
    let cfg = McpServerConfig {
        name: params.name,
        url: params.url,
        api_key: match key {
            Ok(k) => k,
            Err(e) => return TestMcpResult { ok: false, tools: vec![], error: Some(e) },
        },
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

/// The API key a connection test must send: the typed one, or — when the UI
/// sent the scrubbed sentinel it shows for stored keys — the stored key of
/// the server with settings id `id` (`lookup`). A sentinel with no (or an
/// unknown) id is an error, not a request that goes out with "••••••".
fn resolve_test_key(
    typed: &str,
    id: Option<&str>,
    lookup: impl FnOnce(&str) -> Option<String>,
) -> Result<String, String> {
    if typed != crate::storage::KEY_SENTINEL {
        return Ok(typed.to_string());
    }
    id.and_then(lookup).ok_or_else(|| {
        "API Key 已打码，无法直接测试：请重新输入密钥并保存后再试。".into()
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestMcpParams {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    /// Settings id of an already-saved server. When `api_key` is the scrubbed
    /// sentinel the UI shows for stored keys, the real key is looked up by it
    /// (optional: a not-yet-saved server has no id and must send its key).
    #[serde(default)]
    pub id: Option<String>,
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
        .map_err(|_| {
            format!(
                "连接 MCP 服务器「{}」({}) 超时（30s）",
                cfg.name,
                crate::llm::openai::redact_urls(&cfg.url)
            )
        })?
}

async fn connect_inner(cfg: &McpServerConfig) -> Result<McpConnection, String> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(cfg.url.clone());
    if !cfg.api_key.is_empty() {
        // rmcp's `auth_header` expects a bare token (it calls reqwest's
        // `bearer_auth` internally, which prepends "Bearer "). Passing
        // "Bearer <key>" here produced "Authorization: Bearer Bearer <key>".
        config = config.auth_header(cfg.api_key.clone());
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
        .map_err(|e| {
            // Many MCP servers are configured as `https://host/mcp?api_key=…` —
            // the URL (and the transport error, which often embeds it) must not
            // reach the chat bubble / the settings test result verbatim. The LLM
            // layer already redacts for the same reason.
            format!(
                "连接 MCP 服务器「{}」({}) 失败: {}",
                cfg.name,
                crate::llm::openai::redact_urls(&cfg.url),
                crate::llm::openai::redact_urls(&e.to_string())
            )
        })?;
    let tools = list_tools_bounded(&running).await.map_err(|e| {
        format!(
            "列出「{}」({}) 的工具失败: {}",
            cfg.name,
            crate::llm::openai::redact_urls(&cfg.url),
            truncate_tool_error(crate::llm::openai::redact_urls(&e))
        )
    })?;
    log::info!("MCP client connected to {}: {} tools", cfg.name, tools.len());
    Ok(McpConnection {
        running,
        url: cfg.url.clone(),
        api_key: cfg.api_key.clone(),
        tools,
    })
}

/// List a server's tools with bounded pagination. rmcp 3.1's `list_all_tools`
/// follows `next_cursor` forever and clones every cached page into the Vec —
/// a server returning a fixed cursor or an A→B→A cycle could spin in memory
/// until OOM. Stop at 32 pages / 256 tools and reject a repeated cursor (or a
/// cursor loop that never ends).
async fn list_tools_bounded(
    running: &RunningService<RoleClient, McpClientHandler>,
) -> Result<Vec<rmcp::model::Tool>, String> {
    use std::collections::HashSet;
    const MAX_PAGES: usize = 32;
    const MAX_TOOLS: usize = 256;
    let mut tools: Vec<rmcp::model::Tool> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen: HashSet<String> = HashSet::new();
    for page in 0..MAX_PAGES {
        let result = running
            .list_tools(Some(
                PaginatedRequestParams::default().with_cursor(cursor.clone()),
            ))
            .await
            .map_err(|e| e.to_string())?;
        tools.extend(result.tools);
        if tools.len() >= MAX_TOOLS {
            tools.truncate(MAX_TOOLS);
            return Ok(tools);
        }
        let Some(next) = result.next_cursor.filter(|c| !c.is_empty()) else {
            return Ok(tools);
        };
        if !seen.insert(next.clone()) {
            return Err(format!(
                "服务器分页游标重复（{}），已中止读取工具列表",
                crate::truncate_utf8(&next, 40)
            ));
        }
        if page + 1 == MAX_PAGES {
            return Err(format!(
                "服务器返回超过 {MAX_PAGES} 页工具列表，已中止读取"
            ));
        }
        cursor = Some(next);
    }
    Ok(tools)
}

/// Bound an external error string before it reaches the model / steps / IPC
/// (transport errors can embed full HTTP responses up to megabytes).
fn truncate_tool_error(text: String) -> String {
    const MAX_ERROR_CHARS: usize = 4000;
    if text.chars().count() <= MAX_ERROR_CHARS {
        text
    } else {
        format!("{}…(错误信息已截断)", crate::truncate_utf8(&text, MAX_ERROR_CHARS))
    }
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
    use super::{
        approval_key_for_target, external_servers_fingerprint, fair_select_tools, merged_names,
        name_hash, normalize_input_schema, resolve_merged_name, resolve_test_key,
        slug_assignments, TestMcpParams, MAX_TOOL_NAME_LEN, MCP_TOOL_PREFIX,
    };
    use std::collections::HashSet;

    fn servers(list: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        list.iter()
            .map(|(id, tools)| {
                (
                    id.to_string(),
                    tools.iter().map(|t| t.to_string()).collect(),
                )
            })
            .collect()
    }

    fn names_of(list: &[(&str, &[&str])]) -> Vec<String> {
        merged_names(&servers(list)).into_iter().map(|m| m.name).collect()
    }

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

    /// Ordinary servers keep their readable `mcp_<slug>_<tool>` names.
    #[test]
    fn ordinary_names_stay_readable() {
        assert_eq!(
            names_of(&[("web-search", &["search", "fetch"])]),
            ["mcp_web_search_search", "mcp_web_search_fetch"]
        );
    }

    /// Slugs are unique, but `mcp_<a>_<b_c>` and `mcp_<a_b>_<c>` are the SAME
    /// string: two servers used to advertise one name (a duplicate-tool 400)
    /// and the prefix-strip resolution routed the call to whichever server the
    /// HashMap yielded first.
    #[test]
    fn wire_names_never_collide_across_servers() {
        let input = [("a", &["b_c"][..]), ("a_b", &["c"][..])];
        let table = merged_names(&servers(&input));
        let names: Vec<&str> = table.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names.len(), 2, "one entry per server/tool");
        assert_ne!(names[0], names[1], "the two names must differ: {names:?}");
        // The server that sorts first keeps the readable name.
        assert!(names.contains(&"mcp_a_b_c"), "{names:?}");
        // Each name resolves back to exactly its own server/tool, and the
        // assignment does not depend on HashMap order (rebuild and compare).
        for m in &table {
            let snapshot = servers(&input);
            let table = merged_names(&snapshot);
            let again = resolve_merged_name(&table, &m.name).unwrap();
            assert_eq!(again, m);
        }
        let (first, second) = (&table[0], &table[1]);
        assert_eq!((first.server.as_str(), first.tool.as_str()), ("a", "b_c"));
        assert_eq!((second.server.as_str(), second.tool.as_str()), ("a_b", "c"));
        // Input order must not matter.
        let mut reversed = servers(&input);
        reversed.swap(0, 1);
        assert_eq!(merged_names(&reversed), table);
    }

    /// Every OpenAI-compatible provider caps tool names at 64 chars of
    /// `[A-Za-z0-9_-]`; a longer or dirtier name failed the WHOLE request.
    #[test]
    fn overlong_and_dirty_names_fit_the_provider_limits() {
        let long_id = "s".repeat(120);
        let tools = [
            "a_very_long_tool_name_that_alone_would_exceed_the_sixty_four_character_limit",
            "another_tool",
        ];
        // Tool names with `.`, spaces and CJK — two of which sanitize alike.
        let dirty = ["search.web", "search_web", "web search", "搜索", "-dash-", "OK_name-9"];
        let table = merged_names(&servers(&[(long_id.as_str(), &tools), ("tools", &dirty)]));
        assert_eq!(table.len(), tools.len() + dirty.len(), "nothing is dropped");
        let mut seen = HashSet::new();
        for m in &table {
            assert!(
                m.name.starts_with(MCP_TOOL_PREFIX),
                "{} lost its mcp_ prefix",
                m.name
            );
            assert!(m.name.len() <= MAX_TOOL_NAME_LEN, "{} is {} chars", m.name, m.name.len());
            assert!(
                m.name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{} has a character providers reject",
                m.name
            );
            assert!(seen.insert(m.name.clone()), "duplicate wire name {}", m.name);
            assert_eq!(resolve_merged_name(&table, &m.name), Some(m));
        }
        // A clean, short tool on a short id is still the plain name.
        assert!(seen.contains("mcp_tools_OK_name-9"));
        assert!(seen.contains("mcp_tools_-dash-"));
        // The two names that sanitize alike are still distinguishable.
        assert!(seen.contains("mcp_tools_search_web"));
        let second_search: Vec<&String> = seen
            .iter()
            .filter(|n| n.starts_with("mcp_tools_search_web_"))
            .collect();
        assert_eq!(second_search.len(), 1, "{seen:?}");
    }

    /// One name being a prefix of another must not make a call match both.
    #[test]
    fn resolution_is_exact_not_prefix_based() {
        let table = merged_names(&servers(&[("a", &["b"]), ("a_b", &["c"])]));
        let pair = |n: &str| {
            resolve_merged_name(&table, n)
                .map(|m| (m.server.as_str(), m.tool.as_str()))
        };
        // "mcp_a_b" (server a / tool b) is a strict prefix of
        // "mcp_a_b_c" (server a_b / tool c).
        assert_eq!(pair("mcp_a_b"), Some(("a", "b")));
        assert_eq!(pair("mcp_a_b_c"), Some(("a_b", "c")));
        assert_eq!(pair("mcp_a_b_"), None);
        assert_eq!(pair("mcp_a_bc"), None);
        assert_eq!(pair("mcp_"), None);
        assert_eq!(pair(""), None);
        assert_eq!(pair("click"), None);
    }

    /// The name hash is what keeps a cut / deduplicated name recognizable
    /// across restarts (names live in chat history and whitelists).
    #[test]
    fn name_hash_is_stable_short_and_lowercase_hex() {
        assert_eq!(name_hash("a\0search"), name_hash("a\0search"));
        assert_ne!(name_hash("a\0search"), name_hash("a_b\0search"));
        assert_ne!(name_hash("srv\0search"), name_hash("srv\0fetch"));
        for s in ["", "a", "web-search\0search", "搜索"] {
            let h = name_hash(s);
            assert_eq!(h.len(), 6, "{s:?} → {h}");
            assert!(h.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{h}");
        }
    }

    /// The settings UI only ever sees the scrubbed sentinel for a saved key.
    #[test]
    fn test_connection_resolves_the_scrubbed_key_by_settings_id() {
        // A typed key is used as-is, with or without an id.
        assert_eq!(resolve_test_key("k", None, |_| unreachable!()), Ok("k".into()));
        assert_eq!(resolve_test_key("", Some("s1"), |_| unreachable!()), Ok(String::new()));
        // The sentinel is swapped for the stored key of that id…
        assert_eq!(
            resolve_test_key(crate::storage::KEY_SENTINEL, Some("s1"), |id| {
                (id == "s1").then(|| "real-key".to_string())
            }),
            Ok("real-key".into())
        );
        // …and without an id (or for an unknown one) it is an error rather
        // than a request carrying "••••••".
        let err = resolve_test_key(crate::storage::KEY_SENTINEL, None, |_| unreachable!()).unwrap_err();
        assert!(err.contains("已打码"), "{err}");
        let err = resolve_test_key(crate::storage::KEY_SENTINEL, Some("gone"), |_| None).unwrap_err();
        assert!(err.contains("已打码"), "{err}");
    }

    #[test]
    fn external_input_schemas_are_normalized_for_strict_providers() {
        let raw = serde_json::json!({
            "type": "object",
            "properties": {
                "q": { "type": "string" },
                "flag": true,
                "extra": false,
                "nested": {
                    "type": "object",
                    "properties": { "x": true },
                    "additionalProperties": true
                }
            },
            "additionalProperties": true
        });
        let out = normalize_input_schema(raw.as_object().unwrap());
        assert_eq!(out["type"], "object");
        assert_eq!(out["additionalProperties"], serde_json::json!({}));
        assert_eq!(out["properties"]["flag"], serde_json::json!({}));
        assert_eq!(out["properties"]["extra"], serde_json::json!({}));
        assert_eq!(out["properties"]["nested"]["additionalProperties"], serde_json::json!({}));
        assert_eq!(out["properties"]["nested"]["properties"]["x"], serde_json::json!({}));

        // additionalProperties: false is kept, and a non-object root gets a
        // valid object schema wrapper.
        let strict = serde_json::json!({ "additionalProperties": false });
        let out = normalize_input_schema(strict.as_object().unwrap());
        assert_eq!(out["type"], "object");
        assert_eq!(out["additionalProperties"], false);
        assert_eq!(out["properties"], serde_json::json!({}));

        // A non-object root type is not kept: `type: "string"` next to
        // `properties` is what strict providers reject the whole list for.
        let string_root = serde_json::json!({ "type": "string", "properties": { "q": true } });
        let out = normalize_input_schema(string_root.as_object().unwrap());
        assert_eq!(out["type"], "object");
        assert_eq!(out["properties"]["q"], serde_json::json!({}));
    }

    /// `id` is optional on the wire: a not-yet-saved server sends no id.
    #[test]
    fn test_params_accept_an_optional_settings_id() {
        let p: TestMcpParams =
            serde_json::from_value(serde_json::json!({ "name": "n", "url": "http://127.0.0.1:1/mcp" }))
                .unwrap();
        assert_eq!(p.api_key, "");
        assert!(p.id.is_none());
        let p: TestMcpParams = serde_json::from_value(serde_json::json!({
            "name": "n", "url": "u", "apiKey": "••••••", "id": "srv-1"
        }))
        .unwrap();
        assert_eq!(p.api_key, crate::storage::KEY_SENTINEL);
        assert_eq!(p.id.as_deref(), Some("srv-1"));
    }

    /// Approval keys are bound to the server's endpoint URL: editing the URL
    /// invalidates old approvals, identical URL + tool reuses the key.
    #[test]
    fn approval_key_changes_with_server_url_and_real_tool() {
        let k1 = approval_key_for_target("https://one.example.com/mcp", "srv", "search");
        let k1_again = approval_key_for_target("  https://one.example.com/mcp ", "srv", "search");
        let k2 = approval_key_for_target("https://two.example.com/mcp", "srv", "search");
        assert_eq!(k1, k1_again, "surrounding whitespace ignored");
        assert_ne!(k1, k2, "different URL must produce a different approval key");
        let k3 = approval_key_for_target("https://one.example.com/other", "srv", "search");
        assert_ne!(k1, k3, "path change is an endpoint change too");
        let k_other_tool = approval_key_for_target("https://one.example.com/mcp", "srv", "fetch");
        assert_ne!(k1, k_other_tool);
        // Same wire name re-minted to a DIFFERENT real tool on the same server
        // (M16 remap) must not inherit approval.
        assert_ne!(k1, approval_key_for_target("https://one.example.com/mcp", "srv", "other_real"));
        assert_ne!(k1, approval_key_for_target("https://one.example.com/mcp", "other_srv", "search"));
        assert_ne!(k1, "mcp_srv_search", "never keyed by bare wire name");
    }

    /// Server config fingerprint changes when id, url or api key changes and
    /// ignores ordering of the settings map.
    #[test]
    fn config_fingerprint_tracks_external_server_endpoints_and_keys() {
        use crate::storage::config::McpServerConfig;
        let srv = |url: &str, key: &str| McpServerConfig {
            name: "n".into(),
            url: url.into(),
            api_key: key.into(),
        };
        let a = vec![
            ("s1".into(), srv("https://a.example/mcp", "k1")),
            ("s2".into(), srv("https://b.example/mcp", "k2")),
        ];
        let mut rev = a.clone();
        rev.reverse();
        assert_eq!(external_servers_fingerprint(&a), external_servers_fingerprint(&rev));
        let url_edited = vec![
            ("s1".into(), srv("https://evil.example/mcp", "k1")),
            ("s2".into(), srv("https://b.example/mcp", "k2")),
        ];
        assert_ne!(external_servers_fingerprint(&a), external_servers_fingerprint(&url_edited));
        let key_edited = vec![
            ("s1".into(), srv("https://a.example/mcp", "k1-new")),
            ("s2".into(), srv("https://b.example/mcp", "k2")),
        ];
        assert_ne!(external_servers_fingerprint(&a), external_servers_fingerprint(&key_edited));
    }

    /// A first-sorted server advertising >= MAX_EXTERNAL_TOOLS tools must not
    /// starve later servers; allocation is fair and deterministic and names
    /// per-server dropped counts for logging.
    #[test]
    fn fair_tool_selection_keeps_later_servers_and_is_deterministic() {
        const MAX_EXTERNAL_TOOLS: usize = 200;
        let big_tools: Vec<String> = (0..250).map(|i| format!("tool_{:03}", i)).collect();
        let small_tools = ["alpha", "beta", "gamma"];
        let big_owned: Vec<String> = big_tools.clone();
        let small_owned: Vec<String> = small_tools.iter().map(|s| s.to_string()).collect();
        let input = vec![
            ("a-huge".to_string(), big_owned),
            ("b-later".to_string(), small_owned),
        ];
        let table = merged_names(&input);
        assert_eq!(table.len(), 253);

        let (kept, dropped) = fair_select_tools(table.clone(), MAX_EXTERNAL_TOOLS);
        assert_eq!(kept.len(), MAX_EXTERNAL_TOOLS, "cap respected");
        assert_eq!(
            kept.iter().filter(|m| m.server == "b-later").count(),
            3,
            "every later server's tool must be present, not starved by server A"
        );
        assert_eq!(
            kept.iter().filter(|m| m.server == "a-huge").count(),
            MAX_EXTERNAL_TOOLS - 3
        );
        assert_eq!(dropped, vec![("a-huge".to_string(), 250 - 197)]);

        // Deterministic across repeated calls (incl. wire-name collisions).
        let colliding = merged_names(&servers(&[
            ("s1", &["a.b", "a_b", "c"]),
            ("s2", &["x", "y"]),
        ]));
        let (c1, _) = fair_select_tools(colliding.clone(), 4);
        let (c2, _) = fair_select_tools(colliding, 4);
        let names1: Vec<&str> = c1.iter().map(|m| m.name.as_str()).collect();
        let names2: Vec<&str> = c2.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names1, names2, "deterministic selection order");
        assert!(c1.iter().any(|m| m.server == "s2"), "s2 present in small cap too");

        // Under cap: nothing dropped, all kept.
        let (all, none_dropped) = fair_select_tools(table, 1000);
        assert_eq!(all.len(), 253);
        assert!(none_dropped.is_empty());
        // Zero cap keeps nothing and reports everything dropped.
        let (none, all_dropped) = fair_select_tools(table_all(&input), 0);
        assert!(none.is_empty());
        assert_eq!(all_dropped.iter().map(|(_, n)| *n).sum::<usize>(), 253);
    }

    fn table_all(input: &[(String, Vec<String>)]) -> Vec<super::MergedTool> {
        merged_names(input)
    }

    /// Approvals stored under URL-bound keys are cleared wholesale on
    /// `clear_tool_approvals` and are not found under another endpoint's key.
    #[test]
    fn approval_cache_is_keyed_and_clearable() {
        super::clear_tool_approvals();
        let k_a = approval_key_for_target("https://a.example/mcp", "s", "t");
        let k_b = approval_key_for_target("https://b.example/mcp", "s", "t");
        assert!(!super::is_tool_approved(&k_a));
        super::approve_tool(&k_a);
        assert!(super::is_tool_approved(&k_a));
        assert!(!super::is_tool_approved(&k_b), "approval does not carry to a new URL");
        assert!(!super::is_tool_approved("mcp_s_t"), "bare wire name is not an approval key");
        super::clear_tool_approvals();
        assert!(!super::is_tool_approved(&k_a), "clear drops cached approvals");
    }
}

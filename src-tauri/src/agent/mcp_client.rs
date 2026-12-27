//! MCP client — the agent's MCP 操作模式.
//!
//! The browser already runs an MCP *server* (mcp.rs) that external AI clients
//! use to control it. This module is the reverse: it connects as an MCP
//! *client* to user-configured external servers (web search, fetch, …) and
//! merges their tools into the agent's tool set, namespaced as
//! `mcp_<server_slug>_<hash6(server)>_<tool>_<hash6(server,tool)>` (<= 64 chars)
//! so wire names are a pure function of `(server_id, tool_name)` and never
//! depend on which other servers happen to be connected.
//!
//! Connections are established lazily (on MCP mode start / test) and cached
//! in Tauri state for the app's lifetime; editing a server's config in
//! settings reconnects on the next use.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CancelledNotificationParam,
    ClientRequest, ContentBlock, ListToolsRequest, PaginatedRequestParams, ServerResult,
};
use rmcp::service::{PeerRequestOptions, RoleClient, RunningService, ServiceError};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig, StreamableHttpClientWorker,
};
use rmcp::{serve_client, ClientHandler};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::llm::provider::{Tool, ToolFunction};
use crate::storage::config::{mcp_servers, McpServerConfig};

/// Prefix of every merged MCP tool name (`mcp_<slug>_<hash>_<tool>_<hash>`).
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
    /// Process-lifetime `wire name -> (server id, real tool name)` bindings.
    /// Entries are NEVER evicted: once a server goes offline or is removed its
    /// rows stay behind as tombstones, so an already-issued wire name can never
    /// be re-pointed at another server or another real tool.
    wire_names: parking_lot::Mutex<WireNameBindings>,
}

/// External tools the user has explicitly approved once in this session.
/// Third-party servers can ship tools with arbitrary side effects (mail, file
/// writes, running shell commands) and untrusted descriptions; in Auto mode
/// they used to run with no confirmation at all. First use of each external
/// tool now asks, and a HUMAN approval is remembered for the session under
/// an endpoint-bound approval key ([`approval_key_for_config`]), never a bare
/// wire name. Only human verdicts are stored — sessionAutoAllow verdicts are
/// temporary and must not outlive the auto-allow session.
static APPROVED_MCP_TOOLS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashSet::new()));

/// Fingerprint of the external server configs at the last `ensure_connected`
/// pass. When server settings change (add/remove/edit url/key) previously
/// cached first-use approvals are dropped too, so an edited server never
/// inherits approvals from an earlier configuration.
static MCP_APPROVAL_CONFIG_FP: std::sync::LazyLock<parking_lot::Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(None));

/// Endpoint + identity + credential-bound approval key: `(endpoint URL,
/// settings server id, REAL remote tool name, api-key fingerprint)` — never
/// the wire name. JSON tuple avoids any delimiter ambiguity. Adding the API-key
/// fingerprint means editing credentials invalidates the entry even without
/// relying solely on the global approval wipe (the secret itself is never put
/// into the key string).
fn approval_key_for_config(
    server_url: &str,
    server_id: &str,
    tool_name: &str,
    api_key: &str,
) -> String {
    serde_json::to_string(&(
        server_url.trim(),
        server_id,
        tool_name,
        fingerprint_hash(api_key),
    ))
    .unwrap_or_default()
}

/// Whether a cached connection is still usable for the CURRENT settings entry
/// and transport state (never call a stale endpoint after a config edit).
fn conn_matches_config(conn: &McpConnection, cfg: &McpServerConfig) -> bool {
    conn.url == cfg.url && conn.api_key == cfg.api_key && !conn.running.is_transport_closed()
}

/// Approval-cache key for a `mcp_…` wire name. Resolves the wire name through
/// the process-lifetime binding table FIRST (never re-minted from today's live
/// `conns` map, M16), then keys the approval by the real `(server_id, tool_name)`
/// plus current endpoint URL and credential fingerprint. Returns `None` when
/// the name was never issued or the target is not currently connected/matching
/// settings — callers fail closed rather than keying a guess.
pub(crate) async fn approval_key(app: &AppHandle, wire_name: &str) -> Option<String> {
    let state = app.try_state::<McpClientState>()?;
    let (server_id, real_tool) = {
        let bindings = state.wire_names.lock();
        bindings
            .resolve(wire_name)
            .map(|(s, t)| (s.to_string(), t.to_string()))
    }?;
    let cfg = mcp_servers(app)
        .into_iter()
        .find(|(id, _)| id == &server_id)
        .map(|(_, c)| c)?;
    {
        let guard = state.conns.lock().await;
        let conn = guard.get(&server_id)?;
        if !conn_matches_config(conn, &cfg)
            || !conn
                .tools
                .iter()
                .any(|t| t.name.as_ref() == real_tool.as_str())
        {
            return None;
        }
    }
    Some(approval_key_for_config(
        &cfg.url,
        &server_id,
        &real_tool,
        &cfg.api_key,
    ))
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
    serde_json::to_string(&rows).unwrap_or_default()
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
    // reqwest (0.13, unified) is built with `rustls-no-provider`; install a
    // crypto provider once before any client gets constructed.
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
    let state = app.state::<McpClientState>();
    // Serialize whole reconnect passes so concurrent turns cannot both connect
    // the same server and overwrite/remove each other's entries. Read settings
    // AFTER acquiring this gate: a caller that snapshotted settings before
    // waiting on the lock could otherwise roll back a newer pass's entries.
    let _ensure_guard = state.ensure.lock().await;
    let servers = mcp_servers(app);
    invalidate_approvals_if_config_changed(&servers);

    let mut stale: Vec<(String, McpServerConfig)> = Vec::new();
    {
        let mut guard = state.conns.lock().await;
        // Evict registry entries whose server no longer exists in settings.
        let ids: HashSet<&str> = servers.iter().map(|(id, _)| id.as_str()).collect();
        guard.retain(|id, _| ids.contains(id.as_str()));
        for (id, cfg) in &servers {
            // A dead transport or mismatched url/api_key counts as stale.
            let is_stale = match guard.get(id) {
                Some(conn) => !conn_matches_config(conn, cfg),
                None => true,
            };
            if is_stale {
                stale.push((id.clone(), cfg.clone()));
            }
        }
    }
    if !stale.is_empty() {
        // Parallel connect: one round bounds the wait at ~30s total rather than
        // 30s × N. Keep (attempted url/key) alongside each result to verify it.
        let results =
            futures_util::future::join_all(stale.into_iter().map(|(id, cfg)| async move {
                let res = connect(Some(app), &cfg).await;
                (id, cfg, res)
            }))
            .await;

        // Settings may have been edited while network connects were in flight.
        // Apply a result ONLY if its target url+key still equals live settings;
        // otherwise drop the freshly built connection without touching newer state.
        let current: HashMap<String, McpServerConfig> = mcp_servers(app).into_iter().collect();
        let mut errors = Vec::new();
        {
            let mut guard = state.conns.lock().await;
            for (id, attempted, res) in results {
                let still_current = current
                    .get(&id)
                    .is_some_and(|c| c.url == attempted.url && c.api_key == attempted.api_key);
                if !still_current {
                    log::info!(
                        "MCP server '{}' config changed during connect; discarding stale attempt",
                        id
                    );
                    continue;
                }
                match res {
                    Ok(conn) => {
                        guard.insert(id, conn);
                    }
                    Err(e) => {
                        // Single-flight lock is still held, and config has not
                        // changed: no newer healthy entry could have been inserted.
                        guard.remove(&id);
                        errors.push(e);
                    }
                }
            }
            guard.retain(|id, conn| {
                current
                    .get(id)
                    .is_some_and(|cfg| conn_matches_config(conn, cfg))
            });
        }
        let healthy = state.conns.lock().await.len();
        return if healthy > 0 || current.is_empty() {
            Ok(errors)
        } else {
            Err(if errors.is_empty() {
                "没有可用的 MCP 服务器连接".into()
            } else {
                errors.join("\n")
            })
        };
    }
    let healthy = state.conns.lock().await.len();
    if healthy > 0 || servers.is_empty() {
        Ok(Vec::new())
    } else {
        Err("没有可用的 MCP 服务器连接".into())
    }
}

/// Number of servers currently connected (0 when none configured).
pub async fn connected_count(app: &AppHandle) -> usize {
    app.state::<McpClientState>().conns.lock().await.len()
}

/// Hard caps on what external servers can inject into EVERY model request.
/// 128 tools stays within strict OpenAI-compatible tool-count ceilings, and
/// 256 KiB of serialized tool JSON bounds the tool-definition slice of the
/// context window (`est_tools_tokens` in llm/provider/types.rs serializes the
/// whole tools array each round, so a byte cap directly bounds its input).
const MAX_EXTERNAL_TOOLS: usize = 128;
const MAX_EXTERNAL_TOOL_BYTES: usize = 256 * 1024;
const MAX_DESCRIPTION_BYTES: usize = 4_000;
const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_SCHEMA_NODES: usize = 4_096;
const MAX_SCHEMA_DEPTH: usize = 16;

/// Single timeout budget for an external MCP `tools/call` (owned here — do NOT
/// wrap `call_tool` in another equal-duration timeout at the dispatch layer).
pub(crate) const MCP_CALL_TIMEOUT_SECS: u64 = 60;
/// Per-page timeout for `tools/list` during connect; lower than the outer 30s
/// connect budget so rmcp cancellation fires before the whole connect drops.
const LIST_PAGE_TIMEOUT_SECS: u64 = 20;
/// How long to wait for delivery of `notifications/cancelled` on timeout.
const CANCEL_DELIVERY_GRACE_SECS: u64 = 5;
/// Maximum number of pages fetched for one server's `tools/list`.
const MAX_TOOL_LIST_PAGES: usize = 20;
/// Maximum tools accepted from one server across all pages (fail closed above).
const MAX_TOOLS_PER_SERVER: usize = 256;

/// All merged MCP tools as LLM tool schemas, under their stable wire names.
/// Callers should have run [`ensure_connected`] first. Bad or pathological
/// schemas are skipped individually (never poisoning the whole batch).
pub async fn tool_schemas(app: &AppHandle) -> Vec<Tool> {
    let Some(state) = app.try_state::<McpClientState>() else {
        return vec![];
    };
    let configured: HashMap<String, McpServerConfig> = mcp_servers(app).into_iter().collect();
    // Snapshot only connections that still match live settings; release the
    // async mutex BEFORE normalization and wire-name binding (pure CPU work).
    let snapshot: Vec<(String, Vec<rmcp::model::Tool>)> = {
        let guard = state.conns.lock().await;
        guard
            .iter()
            .filter_map(|(id, conn)| {
                let cfg = configured.get(id)?;
                if conn_matches_config(conn, cfg) {
                    Some((id.clone(), conn.tools.clone()))
                } else {
                    None
                }
            })
            .collect()
    };
    let outcome = {
        let mut bindings = state.wire_names.lock();
        build_tool_schemas(
            snapshot,
            MAX_EXTERNAL_TOOLS,
            MAX_EXTERNAL_TOOL_BYTES,
            &mut bindings,
        )
    };
    if !outcome.budget_dropped.is_empty() {
        let detail = format_dropped_counts(&outcome.budget_dropped);
        log::warn!(
            "external MCP tools exceed budget (max {} tools / {} bytes); dropping overflow fairly ({})",
            MAX_EXTERNAL_TOOLS,
            MAX_EXTERNAL_TOOL_BYTES,
            detail
        );
    }
    if !outcome.schema_dropped.is_empty() {
        let detail = format_dropped_counts(&outcome.schema_dropped);
        log::warn!(
            "skipping external MCP tools with invalid/oversized input schemas ({})",
            detail
        );
    }
    outcome.tools
}

fn format_dropped_counts(rows: &[(String, usize)]) -> String {
    rows.iter()
        .map(|(id, n)| format!("server '{}' dropped {} tool(s)", id, n))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Default)]
struct ToolBuildOutcome {
    tools: Vec<Tool>,
    budget_dropped: Vec<(String, usize)>,
    schema_dropped: Vec<(String, usize)>,
}

/// Deterministically select external tools under BOTH a count cap and a total
/// serialized byte cap, normalize their schemas, and intern their stable wire
/// names into `bindings`.
///
/// Fairness: servers are sorted by id and visited round-robin (slot 0 of every
/// server, then slot 1, …), so a first-sorted server with hundreds of tools
/// cannot starve later servers. Under the byte cap we CONTINUE past a tool that
/// does not fit (a smaller tool from another server may still fit). Tools with
/// invalid/oversize schemas are skipped and counted separately from budget drops.
fn build_tool_schemas(
    mut servers: Vec<(String, Vec<rmcp::model::Tool>)>,
    max_tools: usize,
    max_total_bytes: usize,
    bindings: &mut WireNameBindings,
) -> ToolBuildOutcome {
    servers.sort_by(|a, b| a.0.cmp(&b.0));

    let mut totals = Vec::with_capacity(servers.len());
    let mut buckets: Vec<VecDeque<(String, rmcp::model::Tool)>> = Vec::with_capacity(servers.len());
    for (id, mut tools) in servers {
        // Canonical order + dedupe repeated tool names from a buggy server so
        // we never emit two `Tool` entries with the same function name (400).
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let mut seen_names = HashSet::new();
        tools.retain(|t| seen_names.insert(t.name.to_string()));
        totals.push((id.clone(), tools.len()));
        buckets.push(
            tools
                .into_iter()
                .map(|t| (id.clone(), t))
                .collect::<VecDeque<_>>(),
        );
    }

    let mut kept: Vec<Tool> = Vec::new();
    let mut kept_per_server = vec![0usize; buckets.len()];
    let mut schema_dropped_per_server = vec![0usize; buckets.len()];
    // Account for JSON array brackets `[ ]` plus one separator byte per element.
    let mut used_bytes: usize = 2;

    loop {
        let mut any = false;
        for idx in 0..buckets.len() {
            let Some((server_id, raw_tool)) = buckets[idx].pop_front() else {
                continue;
            };
            any = true;
            if kept.len() >= max_tools {
                continue; // accounted in budget_dropped below
            }
            let Some(parameters) = normalize_input_schema(&raw_tool.input_schema) else {
                schema_dropped_per_server[idx] += 1;
                continue;
            };
            let Some(name) = bindings.intern(&server_id, raw_tool.name.as_ref()) else {
                continue; // binding table full: fail closed, counted as budget drop
            };
            let description = bound_description(
                raw_tool
                    .description
                    .as_deref()
                    .unwrap_or("(no description)"),
            );
            let tool = Tool {
                kind: "function".into(),
                function: ToolFunction {
                    name,
                    description,
                    parameters,
                },
            };
            let Ok(encoded) = serde_json::to_vec(&tool) else {
                schema_dropped_per_server[idx] += 1;
                continue;
            };
            let len = encoded.len();
            if len > max_total_bytes
                || used_bytes.saturating_add(len.saturating_add(1)) > max_total_bytes
            {
                continue;
            }
            used_bytes += len + 1;
            kept.push(tool);
            kept_per_server[idx] += 1;
        }
        if !any {
            break;
        }
    }

    let mut budget_dropped = Vec::new();
    let mut schema_dropped = Vec::new();
    for (idx, (id, total)) in totals.into_iter().enumerate() {
        let sd = schema_dropped_per_server[idx].min(total);
        let bd = total
            .saturating_sub(kept_per_server[idx])
            .saturating_sub(sd);
        if bd > 0 {
            budget_dropped.push((id.clone(), bd));
        }
        if sd > 0 {
            schema_dropped.push((id, sd));
        }
    }
    ToolBuildOutcome {
        tools: kept,
        budget_dropped,
        schema_dropped,
    }
}

fn bound_description(raw: &str) -> String {
    if raw.len() <= MAX_DESCRIPTION_BYTES {
        return raw.to_string();
    }
    const SUFFIX: &str = "…(description truncated)";
    let keep = MAX_DESCRIPTION_BYTES.saturating_sub(SUFFIX.len());
    format!("{}{SUFFIX}", crate::truncate_utf8(raw, keep))
}

/// JSON Schema keywords whose value is a map of child schemas.
const SCHEMA_MAP_KEYS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];
/// JSON Schema keywords whose value is an array of child schemas.
const SCHEMA_ARRAY_KEYS: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
/// JSON Schema keywords whose value is a single child schema.
const SCHEMA_SINGLE_KEYS: [&str; 11] = [
    "items",
    "additionalItems",
    "additionalProperties",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contains",
    "not",
    "if",
    "then",
    "else",
    "propertyNames",
];

/// Normalize an external tool's JSON Schema for strict OpenAI/Anthropic-compatible
/// providers, or return `None` if the tool's schema is pathological (over byte or
/// node budget) so `build_tool_schemas` can skip ONLY that tool and warn.
///
/// - root is always `"type": "object"` with `properties` unless `$ref` is used;
/// - boolean sub-schemas (`"items": true`, boolean `properties`/`anyOf`/`$defs`
///   entries, etc.) become safe `{}` objects, except `additionalProperties: false`
///   which strict providers understand and existing tests rely on;
/// - recursion depth is hard-capped (`depth >= MAX_SCHEMA_DEPTH` prunes without
///   inspecting the subtree, so output depth and drop recursion are bounded);
/// - node budget and raw + normalized byte budgets bound CPU and memory even for
///   adversarial maps/arrays with millions of entries (loops stop via `?` as soon
///   as the budget is exhausted, never iterating the rest of the container).
fn normalize_input_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    let raw_len = serde_json::to_vec(schema).ok()?.len();
    if raw_len > MAX_TOOL_SCHEMA_BYTES {
        return None;
    }
    let mut budget = MAX_SCHEMA_NODES;
    let mut root_map = normalize_schema_object(schema, 0, &mut budget).ok()?;
    if root_map.get("type").and_then(|t| t.as_str()) != Some("object") {
        root_map.insert("type".into(), serde_json::json!("object"));
    }
    if !root_map.contains_key("properties") && !root_map.contains_key("$ref") {
        root_map.insert("properties".into(), serde_json::json!({}));
    }
    let root = serde_json::Value::Object(root_map);
    let norm_len = serde_json::to_vec(&root).ok()?.len();
    if norm_len > MAX_TOOL_SCHEMA_BYTES {
        return None;
    }
    Some(root)
}

fn take_schema_budget(budget: &mut usize) -> Result<(), ()> {
    if *budget == 0 {
        Err(())
    } else {
        *budget -= 1;
        Ok(())
    }
}

fn normalize_schema_object(
    map: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
    budget: &mut usize,
) -> Result<serde_json::Map<String, serde_json::Value>, ()> {
    take_schema_budget(budget)?;
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        if SCHEMA_MAP_KEYS.contains(&key.as_str()) {
            let mut children = serde_json::Map::new();
            if let serde_json::Value::Object(map) = value {
                for (ck, cv) in map {
                    // Stops via `?` as soon as budget hits 0 — never walks a
                    // multi-million-entry map after refusing the schema.
                    children.insert(
                        ck.clone(),
                        normalize_schema_value(cv, depth + 1, budget, false)?,
                    );
                }
            }
            out.insert(key.clone(), serde_json::Value::Object(children));
        } else if SCHEMA_ARRAY_KEYS.contains(&key.as_str()) {
            if let serde_json::Value::Array(items) = value {
                let mut normalized = Vec::new();
                for item in items {
                    normalized.push(normalize_schema_value(item, depth + 1, budget, false)?);
                }
                // Empty `anyOf`/`allOf`/`oneOf` arrays are rejected by strict
                // providers; omit an empty/malformed composition keyword.
                if !normalized.is_empty() {
                    out.insert(key.clone(), serde_json::Value::Array(normalized));
                }
            }
        } else if SCHEMA_SINGLE_KEYS.contains(&key.as_str()) {
            let keep_false = key == "additionalProperties";
            out.insert(
                key.clone(),
                normalize_schema_value(value, depth + 1, budget, keep_false)?,
            );
        } else {
            // Non-schema keywords (`type`, `required`, `enum`, `uniqueItems`,
            // `readOnly`, `$ref`, …) keep their literal values (booleans here are
            // keyword flags/values, NOT boolean sub-schemas). Bounded by raw bytes.
            take_schema_budget(budget)?;
            out.insert(key.clone(), value.clone());
        }
    }
    Ok(out)
}

fn normalize_schema_value(
    value: &serde_json::Value,
    depth: usize,
    budget: &mut usize,
    keep_false: bool,
) -> Result<serde_json::Value, ()> {
    // Prune before touching child containers so recursion never exceeds this cap.
    if depth >= MAX_SCHEMA_DEPTH {
        take_schema_budget(budget)?;
        return Ok(serde_json::json!({}));
    }
    match value {
        serde_json::Value::Object(map) => Ok(serde_json::Value::Object(normalize_schema_object(
            map, depth, budget,
        )?)),
        serde_json::Value::Bool(b) => {
            take_schema_budget(budget)?;
            if keep_false && !*b {
                Ok(serde_json::Value::Bool(false))
            } else {
                Ok(serde_json::json!({}))
            }
        }
        // Non-object/non-bool garbage in a schema position (numbers, strings,
        // null, draft-04 tuple arrays, …) becomes an open object schema `{}`.
        _ => {
            take_schema_budget(budget)?;
            Ok(serde_json::json!({}))
        }
    }
}

/// Longest tool name OpenAI-compatible providers accept; beyond it the whole
/// request is rejected (the allowed alphabet is `[A-Za-z0-9_-]`).
const MAX_TOOL_NAME_LEN: usize = 64;
/// Bound on the human-readable server slug prefix inside a wire name.
const MAX_SERVER_SLUG_LEN: usize = 16;
/// Never evict tombstones when the table fills; refuse to mint beyond this.
const MAX_BOUND_WIRE_NAMES: usize = 65_536;

/// Process-lifetime registry of issued wire names.
///
/// `by_name` and `by_target` are insert-only for the lifetime of `McpClientState`:
/// - A wire name once issued to `(server_id, real_tool_name)` resolves to that
///   pair FOREVER, even after the server disconnects, is deleted, or other
///   servers connect (those stale rows ARE the tombstones — offline names are
///   still occupied and can never be reassigned to another pair).
/// - Re-interning the same `(server_id, real_tool_name)` returns its original
///   wire name.
/// - Only a genuine candidate collision with a DIFFERENT pair receives a
///   deterministic incrementing suffix (`_2`, `_3`, …) inside the 64-char cap.
#[derive(Default, Debug)]
struct WireNameBindings {
    by_name: HashMap<String, (String, String)>,
    by_target: HashMap<(String, String), String>,
}

impl WireNameBindings {
    fn intern(&mut self, server_id: &str, tool_name: &str) -> Option<String> {
        let base = candidate_wire_name(server_id, tool_name);
        self.intern_candidate(base, server_id, tool_name, MAX_BOUND_WIRE_NAMES)
    }

    /// Core binding logic with injectable candidate & capacity so tests can
    /// deterministically simulate a hash collision or a full table.
    fn intern_candidate(
        &mut self,
        base: String,
        server_id: &str,
        tool_name: &str,
        max_entries: usize,
    ) -> Option<String> {
        let key = (server_id.to_string(), tool_name.to_string());
        if let Some(existing) = self.by_target.get(&key) {
            return Some(existing.clone());
        }
        if self.by_name.len() >= max_entries {
            log::warn!(
                "MCP wire-name binding table reached its {}-entry ceiling; refusing to mint (tombstones never evicted)",
                max_entries
            );
            return None;
        }
        let mut candidate = base.clone();
        let mut attempt = 1u32;
        while self.by_name.contains_key(&candidate) {
            attempt += 1;
            let suffix = format!("_{attempt}");
            let keep = MAX_TOOL_NAME_LEN.saturating_sub(suffix.len());
            candidate = format!("{}{}", crate::truncate_utf8(&base, keep), suffix);
        }
        self.by_name.insert(candidate.clone(), key.clone());
        self.by_target.insert(key, candidate.clone());
        Some(candidate)
    }

    fn resolve(&self, wire_name: &str) -> Option<(&str, &str)> {
        self.by_name
            .get(wire_name)
            .map(|(server, tool)| (server.as_str(), tool.as_str()))
    }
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

fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Stable, dependency-free 64-bit FNV-1a, folded to 6 hex chars (bits 24..48 —
/// well mixed even for short names). Deliberately NOT `DefaultHasher`: its
/// output may change between Rust versions, and wire names are persisted in
/// chat history and user whitelists, so they must stay identical across runs.
fn name_hash(s: &str) -> String {
    format!("{:06x}", (fnv1a64(s) >> 24) & 0x00ff_ffff)
}

/// 64-bit lowercase hex fingerprint for credential/approval fingerprints.
fn fingerprint_hash(s: &str) -> String {
    format!("{:016x}", fnv1a64(s))
}

/// Pure candidate wire name: a function ONLY of `(server_id, tool_name)` — never
/// of the connected server set, HashMap iteration order, or who connected first.
///
/// Format: `mcp_<server_slug>_<hash6(server_id)>_<tool_slug>_<hash6(server,tool)>`
/// - `server_slug` is sanitized lowercase ASCII (max 16 chars);
/// - `hash6(server_id)` distinguishes server ids that sanitize alike (`web-search`
///   vs `web_search`) deterministically, with no cross-server slug arbitration;
/// - `tool_slug` is sanitized to `[A-Za-z0-9_-]` and truncated to fit 64 chars;
/// - `hash6(server_id, tool_name)` at the end makes sanitize-colliding tools
///   (`search.web` vs `search_web`) and truncated tool names distinct by pure
///   function too (combined with the server hash, two distinct pairs share a
///   candidate only on a ~2^-48 double hash collision — handled by the binding
///   table's incrementing suffix + permanent tombstones).
fn candidate_wire_name(server_id: &str, tool_name: &str) -> String {
    let raw_slug = slug_of(server_id);
    let server_slug = crate::truncate_utf8(&raw_slug, MAX_SERVER_SLUG_LEN);
    let server_hash = name_hash(server_id);
    let pair_hash = name_hash(&format!("{server_id}\0{tool_name}"));
    let mut tool_slug = sanitize_tool_name(tool_name);
    if tool_slug.is_empty() {
        tool_slug = "tool".into();
    }
    // Fixed chars: "mcp_" (4) + slug + "_" (1) + sh (6) + "_" (1) + "_" (1) + th (6)
    // = 19 + slug.len(). tool_budget >= 29 because slug.len() <= 16.
    let fixed = MCP_TOOL_PREFIX.len() + server_slug.len() + 1 + 6 + 1 + 1 + 6;
    let tool_budget = MAX_TOOL_NAME_LEN.saturating_sub(fixed);
    if tool_slug.len() > tool_budget {
        // `sanitize_tool_name` output is pure ASCII, so any byte index is a char boundary.
        tool_slug.truncate(tool_budget);
    }
    format!(
        "{}{}_{}_{}_{}",
        MCP_TOOL_PREFIX, server_slug, server_hash, tool_slug, pair_hash
    )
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

/// Execute an issued `mcp_…` wire name and render the result as text.
///
/// Resolution NEVER recomputes names from the live `conns` HashMap: it looks
/// up the process-lifetime binding table, then verifies that `server_id` is
/// still in settings and its live connection matches current url/api_key.
pub async fn call_tool(
    app: &AppHandle,
    full_name: &str,
    args: serde_json::Value,
) -> Result<String, String> {
    call_tool_inner(app, full_name, args, std::future::pending::<()>()).await
}

/// [`call_tool`] with an external cancellation future (the built-in Agent's
/// `controller.wait_cancelled(task_id)`). When `cancel` completes before the
/// response, the call stops waiting immediately, sends `notifications/cancelled`
/// (bounded by the cancel-delivery grace) so the remote server can abort and
/// rmcp drops its pending responder, and returns a cancellation error
/// distinguishable from a 60s timeout.
pub(crate) async fn call_tool_cancellable(
    app: &AppHandle,
    full_name: &str,
    args: serde_json::Value,
    cancel: impl std::future::Future<Output = ()> + Send,
) -> Result<String, String> {
    call_tool_inner(app, full_name, args, cancel).await
}

async fn call_tool_inner<F>(
    app: &AppHandle,
    full_name: &str,
    args: serde_json::Value,
    cancel: F,
) -> Result<String, String>
where
    F: std::future::Future<Output = ()> + Send,
{
    let state = app.state::<McpClientState>();
    let (server_id, tool_name) = {
        let bindings = state.wire_names.lock();
        bindings
            .resolve(full_name)
            .map(|(s, t)| (s.to_string(), t.to_string()))
    }
    .ok_or_else(|| {
        format!(
            "未知的或未签发的 MCP 工具 `{}`（未发送请求；请只调用本轮工具列表中提供的名称）",
            crate::truncate_utf8(full_name, 80)
        )
    })?;

    let cfg = mcp_servers(app)
        .into_iter()
        .find(|(id, _)| id == &server_id)
        .map(|(_, c)| c)
        .ok_or_else(|| {
            format!(
                "MCP 工具所属服务器（id={}）已不在当前配置中，已拒绝调用（不会重定向到其他服务器）",
                crate::truncate_utf8(&server_id, 60)
            )
        })?;

    let client_peer: rmcp::service::Peer<RoleClient> = {
        let guard = state.conns.lock().await;
        let conn = guard.get(&server_id).ok_or_else(|| {
            format!(
                "MCP 服务器「{}」当前未连接或暂时离线，未发送工具请求",
                crate::truncate_utf8(&cfg.name, 60)
            )
        })?;
        if !conn_matches_config(conn, &cfg) {
            return Err(format!(
                "MCP 服务器「{}」的连接配置已变更或连接已断开，本次未发送请求；请重试以刷新连接",
                crate::truncate_utf8(&cfg.name, 60)
            ));
        }
        if !conn
            .tools
            .iter()
            .any(|t| t.name.as_ref() == tool_name.as_str())
        {
            return Err(format!(
                "外部服务器已不再提供工具 `{}`，本次未发送请求",
                crate::truncate_utf8(&tool_name, 80)
            ));
        }
        // Clone the Peer handle and DROP the registry lock before awaiting:
        // holding it across the network round-trip serialized EVERY MCP tool call.
        conn.running.peer().clone()
    };

    let params = match args {
        serde_json::Value::Object(map) => {
            CallToolRequestParams::new(tool_name.clone()).with_arguments(map)
        }
        _ => CallToolRequestParams::new(tool_name),
    };
    // `Request` is `#[non_exhaustive]` outside rmcp — use its constructor.
    let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));

    // `send_cancellable_request` gives us a real request id and peer channel.
    // On timeout OR user cancel we do NOT just drop the future:
    // `run_with_timeout_and_cancel` explicitly delivers `notifications/cancelled`
    // for that request id before returning (and the Drop guard fires if our
    // outer future itself is dropped mid-await). In rmcp 3.1's service loop
    // (service.rs `SendTaskResult::Notification` handling, lines ~1457-1466),
    // a `CancelledNotificationParam.request_id` removes the original request's
    // oneshot sender from `local_responder_pool` and drops it — so neither the
    // remote operation nor the responder entry is leaked. `no_options()` sets
    // `reset_timeout_on_progress = false` and creates no progress watcher and
    // no subscription channel, making `notify_cancelled` equivalent to
    // `RequestHandle::cancel` for cleanup.
    let handle = client_peer
        .send_cancellable_request(request, PeerRequestOptions::no_options())
        .await
        .map_err(|e| {
            format!(
                "调用 {} 发送失败: {}",
                full_name,
                truncate_tool_error(crate::llm::openai::redact_urls(&e.to_string()))
            )
        })?;
    let peer = handle.peer.clone();
    let request_id = handle.id.clone();
    let mut drop_guard = InFlightMcpCancelGuard {
        peer: peer.clone(),
        request_id: request_id.clone(),
        armed: true,
    };
    let response = async move {
        handle
            .rx
            .await
            .unwrap_or(Err(ServiceError::TransportClosed))
    };
    let cancelled_by_user = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag_in_cb = std::sync::Arc::clone(&cancelled_by_user);
    let raw = run_with_timeout_and_cancel(
        Duration::from_secs(MCP_CALL_TIMEOUT_SECS),
        Duration::from_secs(CANCEL_DELIVERY_GRACE_SECS),
        response,
        cancel,
        move |reason: &'static str| {
            if reason != "timeout" {
                flag_in_cb.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            async move {
                if let Err(e) = peer
                    .notify_cancelled(CancelledNotificationParam::new(
                        Some(request_id),
                        Some(format!("external MCP tool call {}", reason)),
                    ))
                    .await
                {
                    log::warn!("failed to deliver MCP tool cancellation notification: {e}");
                }
            }
        },
    )
    .await;
    // `run_with_timeout_and_cancel` already delivered (and awaited, bounded by
    // grace) the notification on timeout/cancel — do not send a duplicate.
    drop_guard.armed = false;
    let Some(raw) = raw else {
        if cancelled_by_user.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tool_cancelled_message(full_name));
        }
        return Err(tool_timeout_message(full_name));
    };
    let server_result = raw.map_err(|e| {
        format!(
            "调用 {} 失败: {}",
            full_name,
            truncate_tool_error(crate::llm::openai::redact_urls(&e.to_string()))
        )
    })?;
    // Same matching as rmcp `call_tool_once` (which itself uses `no_options()`
    // and has no timeout / cancellation on timeout).
    let resp = match server_result {
        ServerResult::CallToolResult(result) => CallToolResponse::Complete(result),
        ServerResult::InputRequiredResult(result) => CallToolResponse::InputRequired(result),
        ServerResult::CreateTaskResult(result) => CallToolResponse::Task(result),
        _ => return Err(format!("{} 返回了未知结果类型", full_name)),
    };
    map_call_tool_response(full_name, resp)
}

/// Best-effort `notifications/cancelled` if the future awaiting an in-flight
/// request is dropped from OUTSIDE (e.g. an outer `tokio::select!` client-cancel
/// branch winning and dropping `call_tool_cancellable`). Disarmed as soon as
/// `run_with_timeout_and_cancel` finishes its own timeout/cancel notification.
struct InFlightMcpCancelGuard {
    peer: rmcp::service::Peer<RoleClient>,
    request_id: rmcp::model::RequestId,
    armed: bool,
}

impl Drop for InFlightMcpCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let peer = self.peer.clone();
        let request_id = self.request_id.clone();
        // `Handle::try_current` never panics if dropped during runtime teardown.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            std::mem::drop(handle.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(CANCEL_DELIVERY_GRACE_SECS),
                    peer.notify_cancelled(CancelledNotificationParam::new(
                        Some(request_id),
                        Some(
                            "external MCP tool call cancelled (caller dropped request)".to_string(),
                        ),
                    )),
                )
                .await;
            }));
        }
    }
}

/// Await `response` up to `timeout` OR until `cancel` completes; on timeout OR
/// external cancel run (and await) `on_stop` with `"timeout"` or
/// `"cancelled by user"` — before returning `None`. Delivery itself is bounded
/// by `cancel_grace` so a wedged transport cannot hang the agent; once the
/// cancel notification is queued in rmcp's peer channel, rmcp's service task
/// still sends it and removes the pending responder even if we stop waiting.
async fn run_with_timeout_and_cancel<T, R, F, C, CF>(
    timeout: Duration,
    cancel_grace: Duration,
    response: R,
    cancel: F,
    on_stop: C,
) -> Option<T>
where
    R: std::future::Future<Output = T>,
    F: std::future::Future<Output = ()>,
    C: FnOnce(&'static str) -> CF,
    CF: std::future::Future<Output = ()>,
{
    tokio::pin!(response);
    tokio::pin!(cancel);
    let reason: &'static str = tokio::select! {
        value = response.as_mut() => return Some(value),
        _ = cancel.as_mut() => "cancelled by user",
        _ = tokio::time::sleep(timeout) => "timeout",
    };
    if tokio::time::timeout(cancel_grace, on_stop(reason))
        .await
        .is_err()
    {
        log::warn!(
            "MCP cancellation delivery did not complete within {:?} ({})",
            cancel_grace,
            reason
        );
    }
    None
}

fn tool_timeout_message(full_name: &str) -> String {
    format!(
        "调用 {} 超时（{}s，TOOL_TIMEOUT）：外部工具超时已请求取消（notifications/cancelled）。远端操作可能已部分执行，请先核实远端状态，避免盲目重复有副作用调用",
        full_name, MCP_CALL_TIMEOUT_SECS
    )
}

fn tool_cancelled_message(full_name: &str) -> String {
    format!(
        "工具调用已被用户取消（调用 {} 已停止等待，并已发送 notifications/cancelled 请求远端停止）。远端操作可能已部分执行，请先核实远端状态，避免盲目重复有副作用调用",
        full_name
    )
}

fn map_call_tool_response(full_name: &str, resp: CallToolResponse) -> Result<String, String> {
    match resp {
        CallToolResponse::Complete(result) => {
            let text = render_call_result(&result);
            // MCP `isError: true` is the protocol's failed-tool result. Map it
            // to Err (same as call/dispatch errors) so chat/react loops mark
            // `ok = false` and prefix `error: ` while the model sees the text.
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
            Err(e) => {
                return TestMcpResult {
                    ok: false,
                    tools: vec![],
                    error: Some(e),
                }
            }
        },
    };
    match connect(Some(&app), &cfg).await {
        Ok(conn) => TestMcpResult {
            ok: true,
            tools: conn.tools.iter().map(|t| t.name.to_string()).collect(),
            error: None,
        },
        Err(e) => TestMcpResult {
            ok: false,
            tools: vec![],
            error: Some(e),
        },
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
    id.and_then(lookup)
        .ok_or_else(|| "API Key 已打码，无法直接测试：请重新输入密钥并保存后再试。".into())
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

/// Connect, with a hard timeout: a server that accepts TCP but never completes
/// the MCP handshake (or hangs listing tools) used to block `ensure_connected`
/// forever — freezing the chat UI / the settings test dialog with no error.
/// Dropping `connect_inner` on this 30s backstop drops the transport/service.
async fn connect(app: Option<&AppHandle>, cfg: &McpServerConfig) -> Result<McpConnection, String> {
    tokio::time::timeout(Duration::from_secs(30), connect_inner(app, cfg))
        .await
        .map_err(|_| {
            format!(
                "连接 MCP 服务器「{}」({}) 超时（30s）",
                cfg.name,
                crate::llm::openai::redact_urls(&cfg.url)
            )
        })?
}

async fn connect_inner(
    app: Option<&AppHandle>,
    cfg: &McpServerConfig,
) -> Result<McpConnection, String> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(cfg.url.clone());
    if !cfg.api_key.is_empty() {
        // rmcp's `auth_header` expects a bare token (it calls reqwest's
        // `bearer_auth` internally, which prepends "Bearer "). Passing
        // "Bearer <key>" here produced "Authorization: Bearer Bearer <key>".
        // Passing auth via rmcp transport config (instead of ClientBuilder
        // `default_headers`) also keeps `custom_headers` supported and works
        // with a prebuilt shared `reqwest::Client` from `net`.
        config = config.auth_header(cfg.api_key.clone());
    }
    // Shared proxy-aware client factory: follows Manual / Off / System proxy
    // settings, bypasses proxies for loopback, and rebuilds on proxy changes.
    // Client-level timeout is a backstop slightly above the 60s protocol tool
    // timeout so rmcp cancellation fires first; list pages have their own 20s cap.
    let client: reqwest::Client = crate::net::try_client_for_request(
        app,
        &cfg.url,
        Duration::from_secs(MCP_CALL_TIMEOUT_SECS + 10),
    )?
    .as_ref()
    .clone();
    let transport =
        StreamableHttpClientTransport::<reqwest::Client>::spawn(StreamableHttpClientWorker::<
            reqwest::Client,
        >::new(client, config));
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
    log::info!(
        "MCP client connected to {}: {} tools",
        cfg.name,
        tools.len()
    );
    Ok(McpConnection {
        running,
        url: cfg.url.clone(),
        api_key: cfg.api_key.clone(),
        tools,
    })
}

/// List a server's tools with bounded pagination. NEVER calls rmcp
/// `list_all_tools()` (whose loop only checks `next_cursor.is_none()` and can
/// spin cloning cached pages until OOM on a fixed cursor or A→B→A cycle).
///
/// Fetches single pages through `send_cancellable_request` (bypassing rmcp's
/// tool-list response cache entirely, so neither cached pages nor new pages are
/// stored in it) with a 20s per-page protocol timeout + cancellation, and runs
/// `collect_paginated_tools` with `HashSet` cursor-cycle detection, a 20-page
/// ceiling and a 256-tool ceiling (fail closed on overflow).
async fn list_tools_bounded(
    running: &RunningService<RoleClient, McpClientHandler>,
) -> Result<Vec<rmcp::model::Tool>, String> {
    let running_ref = running;
    collect_paginated_tools(MAX_TOOL_LIST_PAGES, MAX_TOOLS_PER_SERVER, move |cursor| {
        let r = running_ref;
        async move { fetch_tool_page(r, cursor).await }
    })
    .await
}

async fn fetch_tool_page(
    running: &RunningService<RoleClient, McpClientHandler>,
    cursor: Option<String>,
) -> Result<(Vec<rmcp::model::Tool>, Option<String>), String> {
    let params = PaginatedRequestParams::default().with_cursor(cursor);
    let request = ClientRequest::ListToolsRequest(ListToolsRequest {
        method: Default::default(),
        params: Some(params),
        extensions: Default::default(),
    });
    let handle = running
        .peer()
        .send_cancellable_request(request, PeerRequestOptions::no_options())
        .await
        .map_err(|e| e.to_string())?;
    let peer = handle.peer.clone();
    let request_id = handle.id.clone();
    let response = async move {
        handle
            .rx
            .await
            .unwrap_or(Err(ServiceError::TransportClosed))
    };
    let raw = run_with_timeout_and_cancel(
        Duration::from_secs(LIST_PAGE_TIMEOUT_SECS),
        Duration::from_secs(CANCEL_DELIVERY_GRACE_SECS),
        response,
        std::future::pending::<()>(),
        move |_reason: &'static str| async move {
            let _ = peer
                .notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id),
                    Some("tools/list page timeout".to_string()),
                ))
                .await;
        },
    )
    .await
    .ok_or_else(|| format!("列出工具分页请求超时（{LIST_PAGE_TIMEOUT_SECS}s），已请求取消该请求"))?
    .map_err(|e| e.to_string())?;
    match raw {
        ServerResult::ListToolsResult(page) => Ok((page.tools, page.next_cursor)),
        _ => Err("tools/list 返回了非工具列表响应".into()),
    }
}

/// Pure pagination engine over an injected single-page fetcher — unit-testable
/// without a network connection.
///
/// - `seen` records every cursor actually sent on the wire (plus the just-seen
///   `next_cursor` check against `seen`): a fixed cursor stops on page 2 and an
///   `A → B → A` ring stops on page 3 WITHOUT fetching page 4.
/// - `max_pages` bounds total fetches (`max_pages == 0` fetches nothing); if page
///   `max_pages` still advertises a non-empty `next_cursor`, fail closed with Err.
/// - Cumulative tool count is checked BEFORE `extend` — we never append past
///   `max_tools`, and never return a silently half-cached list on overflow.
/// - Empty string `next_cursor` is treated as end-of-pages (some servers emit
///   `""` instead of `null`).
async fn collect_paginated_tools<F, Fut>(
    max_pages: usize,
    max_tools: usize,
    mut fetch_page: F,
) -> Result<Vec<rmcp::model::Tool>, String>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<rmcp::model::Tool>, Option<String>), String>>,
{
    let mut tools: Vec<rmcp::model::Tool> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut pages = 0usize;

    loop {
        if pages >= max_pages {
            return Err(format!(
                "服务器分页超过 {max_pages} 页上限，已中止读取工具列表"
            ));
        }
        if let Some(current) = &cursor {
            if !seen.insert(current.clone()) {
                return Err(format!(
                    "服务器分页游标重复（{}），已中止读取工具列表",
                    crate::truncate_utf8(current, 40)
                ));
            }
        }
        pages += 1;
        let (batch, next_cursor) = fetch_page(cursor).await?;
        if tools.len().saturating_add(batch.len()) > max_tools {
            return Err(format!(
                "服务器工具数量超过 {max_tools} 个上限，已中止读取工具列表"
            ));
        }
        tools.extend(batch);

        let Some(next) = next_cursor.filter(|c| !c.is_empty()) else {
            return Ok(tools);
        };
        if seen.contains(&next) {
            return Err(format!(
                "服务器分页游标重复（{}），已中止读取工具列表",
                crate::truncate_utf8(&next, 40)
            ));
        }
        if pages >= max_pages {
            return Err(format!(
                "服务器分页超过 {max_pages} 页上限，已中止读取工具列表"
            ));
        }
        if tools.len() >= max_tools {
            return Err(format!(
                "服务器工具数量超过 {max_tools} 个上限，已中止读取工具列表"
            ));
        }
        cursor = Some(next);
    }
}

/// Bound an external error string before it reaches the model / steps / IPC
/// (transport errors can embed full HTTP responses up to megabytes).
fn truncate_tool_error(text: String) -> String {
    const MAX_ERROR_CHARS: usize = 4000;
    if text.chars().count() <= MAX_ERROR_CHARS {
        text
    } else {
        format!(
            "{}…(错误信息已截断)",
            crate::truncate_utf8(&text, MAX_ERROR_CHARS)
        )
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
        approval_key_for_config, build_tool_schemas, candidate_wire_name, collect_paginated_tools,
        external_servers_fingerprint, map_call_tool_response, name_hash, normalize_input_schema,
        run_with_timeout_and_cancel, tool_cancelled_message, tool_timeout_message, TestMcpParams,
        WireNameBindings, MAX_DESCRIPTION_BYTES, MAX_EXTERNAL_TOOLS, MAX_EXTERNAL_TOOL_BYTES,
        MAX_SCHEMA_DEPTH, MAX_SCHEMA_NODES, MAX_TOOL_NAME_LEN, MAX_TOOL_SCHEMA_BYTES,
        MCP_CALL_TIMEOUT_SECS, MCP_TOOL_PREFIX, SCHEMA_ARRAY_KEYS, SCHEMA_MAP_KEYS,
        SCHEMA_SINGLE_KEYS,
    };
    use serde_json::{json, Map, Value};
    use std::collections::{BTreeMap, HashSet};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn remote_tool(name: &str, desc: &str, schema: Value) -> rmcp::model::Tool {
        let obj = schema.as_object().cloned().unwrap_or_default();
        rmcp::model::Tool::new(name.to_string(), desc.to_string(), obj)
    }

    fn simple_schema_tool(name: &str) -> rmcp::model::Tool {
        remote_tool(
            name,
            "a test tool",
            json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        )
    }

    fn assert_allowed_wire_name(name: &str) {
        assert!(name.starts_with(MCP_TOOL_PREFIX), "{name} lost mcp_ prefix");
        assert!(
            name.len() <= MAX_TOOL_NAME_LEN,
            "{name} is {} bytes",
            name.len()
        );
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{name} contains provider-rejected characters"
        );
    }

    #[test]
    fn candidate_wire_names_are_pure_bounded_and_collision_resistant() {
        // Pure function: no other-server argument exists, same pair -> same string.
        let a = candidate_wire_name("web-search", "search");
        let b = candidate_wire_name("web-search", "search");
        assert_eq!(a, b);
        assert_allowed_wire_name(&a);

        // Ids that sanitize to the same slug get distinct, deterministic hashes.
        let s1 = candidate_wire_name("web-search", "search");
        let s2 = candidate_wire_name("web_search", "search");
        let s3 = candidate_wire_name("web.search", "search");
        assert_ne!(s1, s2);
        assert_ne!(s1, s3);
        assert_ne!(s2, s3);

        // Tools that sanitize alike on the SAME server also get distinct names.
        assert_ne!(
            candidate_wire_name("srv", "search.web"),
            candidate_wire_name("srv", "search_web")
        );
        assert_ne!(
            candidate_wire_name("srv", "web search"),
            candidate_wire_name("srv", "搜索")
        );

        // Ambiguous underscore boundaries across servers never collide.
        assert_ne!(
            candidate_wire_name("a", "b_c"),
            candidate_wire_name("a_b", "c")
        );

        // Long ids and long tool names (identical prefix) stay <= 64 and differ.
        let long_id1 = "s".repeat(120);
        let long_id2 = format!("{}b", "s".repeat(119));
        let n1 = candidate_wire_name(&long_id1, &"x".repeat(200));
        let n2 = candidate_wire_name(&long_id1, &format!("{}y", "x".repeat(199)));
        let n3 = candidate_wire_name(&long_id2, &"x".repeat(200));
        for n in [&n1, &n2, &n3] {
            assert_allowed_wire_name(n);
        }
        assert_ne!(n1, n2);
        assert_ne!(n1, n3);

        for id in ["", "搜索", ".", "a", "A"] {
            for tool in ["", ".", "中文工具名", "-dash-", "OK_name-9"] {
                assert_allowed_wire_name(&candidate_wire_name(id, tool));
            }
        }
    }

    #[test]
    fn wire_names_do_not_change_with_connection_order_or_online_set() {
        let pairs = [
            ("a_b", "c"),
            ("a", "b_c"),
            ("web-search", "search"),
            ("web_search", "search"),
            ("srv", "search.web"),
            ("srv", "search_web"),
            (
                "s",
                "a_very_long_tool_name_that_exceeds_the_tool_budget_for_sure_1234567890",
            ),
        ];

        let collect_all = |order: &[usize]| -> BTreeMap<(String, String), String> {
            let mut b = WireNameBindings::default();
            for &i in order {
                b.intern(pairs[i].0, pairs[i].1).unwrap();
            }
            let mut map = BTreeMap::new();
            for (s, t) in pairs {
                let wire = b.intern(s, t).unwrap();
                assert_eq!(b.resolve(&wire), Some((s, t)));
                map.insert((s.to_string(), t.to_string()), wire);
            }
            map
        };

        let forward: Vec<usize> = (0..pairs.len()).collect();
        let mut reverse = forward.clone();
        reverse.reverse();
        let rotated = vec![3, 4, 5, 6, 0, 1, 2];

        let baseline = collect_all(&forward);
        assert_eq!(
            collect_all(&reverse),
            baseline,
            "reverse insertion changed names"
        );
        assert_eq!(
            collect_all(&rotated),
            baseline,
            "rotated insertion changed names"
        );

        // Simulate group B being online FIRST, group A offline; then A joins.
        let group_b = [1usize, 3, 5];
        let group_a = [0usize, 2, 4, 6];
        let mut live_order = Vec::new();
        live_order.extend_from_slice(&group_b);
        live_order.extend_from_slice(&group_a);
        assert_eq!(collect_all(&live_order), baseline);

        // Brand-new servers coming online after issuance never re-point old names.
        let mut b = WireNameBindings::default();
        for (s, t) in pairs {
            b.intern(s, t).unwrap();
        }
        let issued: Vec<(String, &str, &str)> = pairs
            .iter()
            .map(|(s, t)| (b.intern(s, t).unwrap(), *s, *t))
            .collect();
        let newcomer = b.intern("a_b_extra", "c").unwrap();
        assert_allowed_wire_name(&newcomer);
        for (wire, s, t) in &issued {
            assert_eq!(b.resolve(wire), Some((*s, *t)), "issued name re-pointed");
        }
        // Legacy ambiguous names and prefix guesses never resolve.
        assert_eq!(b.resolve("mcp_web_search_search"), None);
        assert_eq!(b.resolve("mcp_a_b"), None);
        assert_eq!(b.resolve("mcp_a_b_"), None);
        assert_eq!(b.resolve("mcp_"), None);
        assert_eq!(b.resolve(""), None);
        assert_eq!(b.resolve("click"), None);
        for (wire, _, _) in &issued {
            assert_eq!(b.resolve(&format!("{wire}_suffix")), None);
        }
    }

    #[test]
    fn forced_collisions_get_unique_names_and_tombstones_are_never_reused() {
        let mut b = WireNameBindings::default();
        let n1 = b
            .intern_candidate("mcp_forced".into(), "s1", "t1", 100)
            .unwrap();
        let n2 = b
            .intern_candidate("mcp_forced".into(), "s2", "t2", 100)
            .unwrap();
        let n3 = b
            .intern_candidate("mcp_forced".into(), "s3", "t3", 100)
            .unwrap();
        assert_eq!(n1, "mcp_forced");
        assert_eq!(n2, "mcp_forced_2");
        assert_eq!(n3, "mcp_forced_3");

        // Same pair always reuses its original binding even with a different candidate.
        assert_eq!(
            b.intern_candidate("mcp_other".into(), "s1", "t1", 100)
                .unwrap(),
            "mcp_forced"
        );

        // Tombstone: s1/t1 goes offline (not advertised anymore); its wire
        // name STILL resolves to (s1, t1) and is never reused by s4.
        let n4 = b
            .intern_candidate("mcp_forced".into(), "s4", "t4", 100)
            .unwrap();
        assert_eq!(n4, "mcp_forced_4");
        assert_eq!(b.resolve("mcp_forced"), Some(("s1", "t1")));
        assert_eq!(b.resolve("mcp_forced_4"), Some(("s4", "t4")));

        // Overlong base collision suffix still fits inside 64 chars.
        let long_base = "m".repeat(80);
        let l1 = b
            .intern_candidate(long_base.clone(), "l1", "t", 100)
            .unwrap();
        let l2 = b.intern_candidate(long_base, "l2", "t", 100).unwrap();
        assert_eq!(l1.len(), 80);
        assert!(l2.len() <= MAX_TOOL_NAME_LEN);
        assert!(l2.ends_with("_2"));

        // Capacity cap refuses new bindings without evicting tombstones, and
        // still serves existing bindings.
        let mut small = WireNameBindings::default();
        assert_eq!(
            small
                .intern_candidate("same".into(), "s1", "t1", 3)
                .as_deref(),
            Some("same")
        );
        assert_eq!(
            small
                .intern_candidate("same".into(), "s2", "t2", 3)
                .as_deref(),
            Some("same_2")
        );
        assert_eq!(
            small
                .intern_candidate("third".into(), "s3", "t3", 3)
                .as_deref(),
            Some("third")
        );
        assert_eq!(small.intern_candidate("fourth".into(), "s4", "t4", 3), None);
        assert_eq!(small.by_name.len(), 3);
        assert_eq!(small.resolve("same"), Some(("s1", "t1")));
        assert_eq!(
            small
                .intern_candidate("same".into(), "s1", "t1", 3)
                .as_deref(),
            Some("same")
        );
    }

    #[test]
    fn name_hash_is_stable_short_and_lowercase_hex() {
        assert_eq!(name_hash("a\0search"), name_hash("a\0search"));
        assert_ne!(name_hash("a\0search"), name_hash("a_b\0search"));
        assert_ne!(name_hash("srv\0search"), name_hash("srv\0fetch"));
        for s in ["", "a", "web-search\0search", "搜索"] {
            let h = name_hash(s);
            assert_eq!(h.len(), 6, "{s:?} -> {h}");
            assert!(
                h.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{h}"
            );
        }
    }

    /// The settings UI only ever sees the scrubbed sentinel for a saved key.
    #[test]
    fn test_connection_resolves_the_scrubbed_key_by_settings_id() {
        assert_eq!(
            super::resolve_test_key("k", None, |_| unreachable!()),
            Ok("k".into())
        );
        assert_eq!(
            super::resolve_test_key("", Some("s1"), |_| unreachable!()),
            Ok(String::new())
        );
        assert_eq!(
            super::resolve_test_key(crate::storage::KEY_SENTINEL, Some("s1"), |id| {
                (id == "s1").then(|| "real-key".to_string())
            }),
            Ok("real-key".into())
        );
        let err = super::resolve_test_key(crate::storage::KEY_SENTINEL, None, |_| unreachable!())
            .unwrap_err();
        assert!(err.contains("已打码"), "{err}");
        let err = super::resolve_test_key(crate::storage::KEY_SENTINEL, Some("gone"), |_| None)
            .unwrap_err();
        assert!(err.contains("已打码"), "{err}");
    }

    /// Walk only JSON Schema positions and assert no boolean sub-schema remains
    /// (except `additionalProperties: false`, which strict providers accept).
    fn assert_clean_schema_positions(v: &Value) {
        match v {
            Value::Object(map) => {
                for k in SCHEMA_MAP_KEYS {
                    if let Some(Value::Object(children)) = map.get(k) {
                        for cv in children.values() {
                            assert!(!cv.is_boolean(), "{k} still has boolean child schema: {cv}");
                            assert_clean_schema_positions(cv);
                        }
                    }
                }
                for k in SCHEMA_ARRAY_KEYS {
                    if let Some(Value::Array(items)) = map.get(k) {
                        assert!(!items.is_empty(), "{k} empty array was not omitted");
                        for iv in items {
                            assert!(!iv.is_boolean(), "{k} still has boolean item: {iv}");
                            assert_clean_schema_positions(iv);
                        }
                    }
                }
                for k in SCHEMA_SINGLE_KEYS {
                    if let Some(sv) = map.get(k) {
                        if k == "additionalProperties" && sv == &Value::Bool(false) {
                            continue;
                        }
                        assert!(!sv.is_boolean(), "{k} still has boolean schema: {sv}");
                        assert_clean_schema_positions(sv);
                    }
                }
            }
            Value::Array(items) => {
                for i in items {
                    assert_clean_schema_positions(i);
                }
            }
            _ => {}
        }
    }

    fn json_depth(v: &Value) -> usize {
        match v {
            Value::Object(m) => 1 + m.values().map(json_depth).max().unwrap_or(0),
            Value::Array(a) => 1 + a.iter().map(json_depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    #[test]
    fn external_input_schemas_are_normalized_for_strict_providers() {
        let raw = json!({
            "type": "object",
            "properties": {
                "q": { "type": "string" },
                "flag": true,
                "extra": false,
                "garbage": 123,
                "nested": {
                    "type": "object",
                    "properties": { "x": true },
                    "additionalProperties": true
                }
            },
            "patternProperties": { "^x": true },
            "$defs": { "d": true },
            "definitions": { "e": false },
            "dependentSchemas": { "q": true },
            "allOf": [true, {"type": "object"}],
            "anyOf": [false],
            "oneOf": [true],
            "prefixItems": [true],
            "items": true,
            "additionalItems": false,
            "unevaluatedProperties": true,
            "unevaluatedItems": true,
            "contains": true,
            "not": true,
            "if": true,
            "then": false,
            "else": true,
            "propertyNames": true,
            "additionalProperties": true,
            "uniqueItems": true,
            "readOnly": true,
            "required": ["q"]
        });
        let out = normalize_input_schema(raw.as_object().unwrap()).expect("valid after cleaning");
        assert_eq!(out["type"], "object");
        assert_eq!(out["additionalProperties"], json!({}));
        assert_eq!(out["properties"]["flag"], json!({}));
        assert_eq!(out["properties"]["extra"], json!({}));
        assert_eq!(out["properties"]["garbage"], json!({}));
        assert_eq!(
            out["properties"]["nested"]["additionalProperties"],
            json!({})
        );
        assert_eq!(out["properties"]["nested"]["properties"]["x"], json!({}));
        assert_eq!(out["uniqueItems"], json!(true));
        assert_eq!(out["readOnly"], json!(true));
        assert_eq!(out["required"], json!(["q"]));
        assert_clean_schema_positions(&out);

        // additionalProperties: false is kept, and properties added on root.
        let strict = json!({ "additionalProperties": false });
        let out = normalize_input_schema(strict.as_object().unwrap()).unwrap();
        assert_eq!(out["type"], "object");
        assert_eq!(out["additionalProperties"], false);
        assert_eq!(out["properties"], json!({}));

        // Non-object root type is replaced by object (no string+properties contradiction).
        let string_root = json!({ "type": "string", "properties": { "q": true } });
        let out = normalize_input_schema(string_root.as_object().unwrap()).unwrap();
        assert_eq!(out["type"], "object");
        assert_eq!(out["properties"]["q"], json!({}));

        // Empty anyOf is omitted rather than emitting `anyOf: []`.
        let empty_any = json!({ "anyOf": [] });
        let out = normalize_input_schema(empty_any.as_object().unwrap()).unwrap();
        assert!(out.get("anyOf").is_none());
    }

    #[test]
    fn deep_and_huge_schemas_are_bounded_and_bad_tools_skipped() {
        // Deeply nested objects (80 levels, well past MAX_SCHEMA_DEPTH).
        let mut node = json!({"type": "string"});
        for _ in 0..80 {
            node = json!({"type": "object", "properties": {"child": node, "flag": true}});
        }
        let out = normalize_input_schema(node.as_object().unwrap()).expect("pruned, not crashed");
        assert_eq!(out["type"], "object");
        assert_clean_schema_positions(&out);
        assert!(
            json_depth(&out) <= 3 * MAX_SCHEMA_DEPTH + 4,
            "depth too large: {}",
            json_depth(&out)
        );

        // Deep `items` chain too.
        let mut item_node = json!(true);
        for _ in 0..80 {
            item_node = json!({"type": "array", "items": item_node});
        }
        let out = normalize_input_schema(item_node.as_object().unwrap()).expect("items pruned");
        assert_eq!(out["type"], "object");
        assert_clean_schema_positions(&out);

        // Node budget exceeded -> reject (None), not a giant or half-walked schema.
        let mut many_props = Map::new();
        for i in 0..(MAX_SCHEMA_NODES + 100) {
            many_props.insert(format!("p{i}"), json!({}));
        }
        let wide = json!({"type": "object", "properties": many_props});
        assert!(normalize_input_schema(wide.as_object().unwrap()).is_none());

        // Raw byte budget exceeded -> reject before deep work.
        let huge_raw = json!({
            "type": "object",
            "description": "x".repeat(MAX_TOOL_SCHEMA_BYTES),
            "properties": {}
        });
        assert!(normalize_input_schema(huge_raw.as_object().unwrap()).is_none());

        // Raw fits, but adding root `properties` pushes normalized bytes over cap.
        let mut m = Map::new();
        m.insert("type".into(), json!("object"));
        m.insert(
            "description".into(),
            json!("x".repeat(MAX_TOOL_SCHEMA_BYTES - 100)),
        );
        let target = MAX_TOOL_SCHEMA_BYTES - 8;
        while serde_json::to_vec(&m).unwrap().len() < target {
            if let Some(Value::String(s)) = m.get_mut("description") {
                s.push('x');
            }
        }
        assert_eq!(serde_json::to_vec(&m).unwrap().len(), target);
        assert!(
            normalize_input_schema(&m).is_none(),
            "normalized size cap not enforced"
        );

        // build_tool_schemas skips ONLY bad-schema tools; good tools from same
        // or other servers are still emitted and bound.
        let good_a = simple_schema_tool("good_a");
        let good_b = simple_schema_tool("good_b");
        let bad_raw = remote_tool("bad_raw", "d", huge_raw);
        let bad_nodes = remote_tool("bad_nodes", "d", wide);
        let snapshot = vec![
            ("a".to_string(), vec![bad_nodes, good_a, bad_raw]),
            ("b".to_string(), vec![good_b]),
        ];
        let mut bindings = WireNameBindings::default();
        let out = build_tool_schemas(
            snapshot,
            MAX_EXTERNAL_TOOLS,
            MAX_EXTERNAL_TOOL_BYTES,
            &mut bindings,
        );
        assert_eq!(
            out.tools.len(),
            2,
            "only the two good tools should survive: {out:?}"
        );
        assert_eq!(out.schema_dropped, vec![("a".to_string(), 2)]);
        assert!(out.budget_dropped.is_empty());
        let mut targets: Vec<(String, String)> = Vec::new();
        for t in &out.tools {
            assert_eq!(t.function.parameters["type"], "object");
            let (sid, rt) = bindings.resolve(&t.function.name).unwrap();
            assert_eq!(t.function.name, candidate_wire_name(sid, rt));
            targets.push((sid.to_string(), rt.to_string()));
        }
        targets.sort();
        assert_eq!(
            targets,
            vec![
                ("a".to_string(), "good_a".to_string()),
                ("b".to_string(), "good_b".to_string())
            ]
        );
    }

    #[test]
    fn tool_count_and_byte_budgets_are_hard_and_fair() {
        let big_tools: Vec<rmcp::model::Tool> = (0..250)
            .map(|i| simple_schema_tool(&format!("tool_{i:03}")))
            .collect();
        let small_tools: Vec<rmcp::model::Tool> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|s| simple_schema_tool(s))
            .collect();
        let snapshot = vec![
            ("b-later".to_string(), small_tools.clone()),
            ("a-huge".to_string(), big_tools.clone()),
        ];
        let mut bindings = WireNameBindings::default();
        let out = build_tool_schemas(
            snapshot.clone(),
            MAX_EXTERNAL_TOOLS,
            MAX_EXTERNAL_TOOL_BYTES,
            &mut bindings,
        );
        assert_eq!(out.tools.len(), MAX_EXTERNAL_TOOLS);
        assert!(serde_json::to_vec(&out.tools).unwrap().len() <= MAX_EXTERNAL_TOOL_BYTES);
        assert!(out.schema_dropped.is_empty());

        let mut kept_big = 0;
        let mut kept_small = 0;
        let mut names = HashSet::new();
        for t in &out.tools {
            assert_allowed_wire_name(&t.function.name);
            assert!(
                names.insert(t.function.name.clone()),
                "duplicate tool name emitted"
            );
            let (sid, rt) = bindings.resolve(&t.function.name).unwrap();
            assert_eq!(t.function.name, candidate_wire_name(sid, rt));
            match sid {
                "a-huge" => kept_big += 1,
                "b-later" => kept_small += 1,
                other => panic!("unexpected server {other}"),
            }
        }
        assert_eq!(kept_small, 3, "later small server must not be starved");
        assert_eq!(kept_big, MAX_EXTERNAL_TOOLS - 3);
        assert_eq!(
            out.budget_dropped,
            vec![("a-huge".to_string(), 250 - kept_big)]
        );

        // Independent of input server order and tool order -> identical output.
        let mut rev = snapshot.clone();
        rev.reverse();
        rev[0].1.reverse();
        let mut b2 = WireNameBindings::default();
        let out2 = build_tool_schemas(rev, MAX_EXTERNAL_TOOLS, MAX_EXTERNAL_TOOL_BYTES, &mut b2);
        assert_eq!(out.tools, out2.tools);

        // Duplicate advertised tool names from one server are deduped.
        let dup_snapshot = vec![(
            "d".to_string(),
            vec![
                simple_schema_tool("same"),
                simple_schema_tool("same"),
                simple_schema_tool("other"),
            ],
        )];
        let mut b3 = WireNameBindings::default();
        let dup_out = build_tool_schemas(dup_snapshot, 100, MAX_EXTERNAL_TOOL_BYTES, &mut b3);
        assert_eq!(dup_out.tools.len(), 2);

        // Byte budget: one huge-schema tool (valid under 64KB schema cap, but
        // bigger than the 32KB total budget here) cannot crowd out small tools.
        let big_enum: Vec<Value> = (0..200)
            .map(|i| json!(format!("{i}_{}", "v".repeat(250))))
            .collect();
        let fat_tool = remote_tool(
            "fat",
            &"d".repeat(3000),
            json!({"type": "object", "enum": big_enum}),
        );
        let mut skinny = simple_schema_tool("skinny");
        skinny.description = Some("s".to_string().into());
        let mix = vec![("s".to_string(), vec![fat_tool, skinny])];
        let mut b4 = WireNameBindings::default();
        let mix_out = build_tool_schemas(mix, 10, 32 * 1024, &mut b4);
        assert_eq!(
            mix_out.tools.len(),
            1,
            "skinny tool must still fit under byte budget"
        );
        assert_eq!(mix_out.budget_dropped, vec![("s".to_string(), 1)]);

        // Zero budgets keep nothing.
        let mut b5 = WireNameBindings::default();
        let zero_count = build_tool_schemas(snapshot.clone(), 0, MAX_EXTERNAL_TOOL_BYTES, &mut b5);
        assert!(zero_count.tools.is_empty());
        assert_eq!(
            zero_count
                .budget_dropped
                .iter()
                .map(|(_, n)| *n)
                .sum::<usize>(),
            253
        );
        let zero_bytes = build_tool_schemas(snapshot, 10, 0, &mut b5);
        assert!(zero_bytes.tools.is_empty());
    }

    #[test]
    fn tool_descriptions_are_truncated_within_byte_cap() {
        let long_desc = "汉".repeat(5_000); // multi-byte UTF-8 boundary exercise
        assert_eq!(super::bound_description("short"), "short");
        let out = super::bound_description(&long_desc);
        assert!(
            out.len() <= MAX_DESCRIPTION_BYTES,
            "description too long: {}",
            out.len()
        );
        assert!(out.ends_with("…(description truncated)"));
    }

    /// `id` is optional on the wire: a not-yet-saved server sends no id.
    #[test]
    fn test_params_accept_an_optional_settings_id() {
        let p: TestMcpParams =
            serde_json::from_value(json!({ "name": "n", "url": "http://127.0.0.1:1/mcp" }))
                .unwrap();
        assert_eq!(p.api_key, "");
        assert!(p.id.is_none());
        let p: TestMcpParams = serde_json::from_value(json!({
            "name": "n", "url": "u", "apiKey": "••••••", "id": "srv-1"
        }))
        .unwrap();
        assert_eq!(p.api_key, crate::storage::KEY_SENTINEL);
        assert_eq!(p.id.as_deref(), Some("srv-1"));
    }

    #[test]
    fn approval_key_changes_with_server_url_and_real_tool() {
        let key = |url: &str, sid: &str, tool: &str, api_key: &str| {
            approval_key_for_config(url, sid, tool, api_key)
        };
        let k1 = key("https://one.example.com/mcp", "srv", "search", "key-1");
        let k1_again = key("  https://one.example.com/mcp ", "srv", "search", "key-1");
        let k2 = key("https://two.example.com/mcp", "srv", "search", "key-1");
        assert_eq!(k1, k1_again);
        assert_ne!(k1, k2);
        assert_ne!(
            k1,
            key("https://one.example.com/other", "srv", "search", "key-1")
        );
        assert_ne!(
            k1,
            key("https://one.example.com/mcp", "srv", "fetch", "key-1")
        );
        assert_ne!(
            k1,
            key(
                "https://one.example.com/mcp",
                "other_srv",
                "search",
                "key-1"
            )
        );
        assert_ne!(k1, "mcp_srv_search");

        // Derived from the REAL target identity (server_id + real tool name +
        // endpoint), never from wire labels.
        let full = key("https://one.example.com/mcp", "srv", "search", "key-1");
        assert_ne!(
            full,
            approval_key_for_config("https://one.example.com/mcp", "srv", "search", "key-2"),
            "api key rotation must change approval key"
        );
        assert_ne!(
            full,
            approval_key_for_config("https://two.example.com/mcp", "srv", "search", "key-1")
        );
        assert_ne!(
            full,
            approval_key_for_config("https://one.example.com/mcp", "srv", "other", "key-1")
        );
        assert_ne!(
            full,
            approval_key_for_config("https://one.example.com/mcp", "other", "search", "key-1")
        );
        assert!(
            !full.contains("key-1"),
            "credential itself must not appear verbatim in key"
        );
    }

    #[test]
    fn approval_cache_binds_resolved_real_target_not_wire_remap() {
        let mut b = WireNameBindings::default();
        let w1 = b.intern("s1", "search_real").unwrap();
        let w2 = b.intern("s1", "other_real").unwrap();
        assert_ne!(w1, w2);

        let key_for_wire = |wire: &str| {
            b.resolve(wire).map(|(sid, rt)| {
                approval_key_for_config("https://one.example.com/mcp", sid, rt, "k")
            })
        };
        let k1 = key_for_wire(&w1).unwrap();
        let k2 = key_for_wire(&w2).unwrap();
        assert_ne!(k1, k2);

        super::clear_tool_approvals();
        assert!(!super::is_tool_approved(&k1));
        super::approve_tool(&k1);
        assert!(super::is_tool_approved(&k1));
        assert!(
            !super::is_tool_approved(&k2),
            "approval does not carry to another real tool"
        );
        assert!(
            !super::is_tool_approved(&w1),
            "bare wire string is never a cache key"
        );
        assert!(!super::is_tool_approved(&approval_key_for_config(
            "https://evil.example.com/mcp",
            "s1",
            "search_real",
            "k"
        )));
        super::clear_tool_approvals();
        assert!(!super::is_tool_approved(&k1));
    }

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
        assert_eq!(
            external_servers_fingerprint(&a),
            external_servers_fingerprint(&rev)
        );
        let url_edited = vec![
            ("s1".into(), srv("https://evil.example/mcp", "k1")),
            ("s2".into(), srv("https://b.example/mcp", "k2")),
        ];
        assert_ne!(
            external_servers_fingerprint(&a),
            external_servers_fingerprint(&url_edited)
        );
        let key_edited = vec![
            ("s1".into(), srv("https://a.example/mcp", "k1-new")),
            ("s2".into(), srv("https://b.example/mcp", "k2")),
        ];
        assert_ne!(
            external_servers_fingerprint(&a),
            external_servers_fingerprint(&key_edited)
        );
    }

    #[tokio::test]
    async fn timeout_branch_runs_and_awaits_cancel_hook_exactly_once() {
        // Fast completion: cancel hook must NEVER be invoked.
        let calls = Arc::new(Mutex::new(0usize));
        let c2 = Arc::clone(&calls);
        let ok = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_timeout_and_cancel(
                Duration::from_secs(5),
                Duration::from_millis(200),
                async { 42 },
                std::future::pending::<()>(),
                move |_reason: &'static str| async move {
                    *c2.lock().unwrap() += 1;
                },
            ),
        )
        .await
        .expect("fast branch must not time out externally");
        assert_eq!(ok, Some(42));
        assert_eq!(*calls.lock().unwrap(), 0);

        // Hanging request: cancel hook runs AND is awaited to completion before return.
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let s2 = Arc::clone(&started);
        let f2 = Arc::clone(&finished);
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_timeout_and_cancel(
                Duration::from_millis(30),
                Duration::from_secs(1),
                std::future::pending::<i32>(),
                std::future::pending::<()>(),
                move |reason: &'static str| async move {
                    assert_eq!(reason, "timeout");
                    s2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    f2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                },
            ),
        )
        .await
        .expect("timeout branch must terminate promptly, not hang");
        assert_eq!(out, None);
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            finished.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "cancel hook must be awaited"
        );

        // Even a wedged cancel transport cannot hang the tool call past grace.
        let out2 = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_timeout_and_cancel(
                Duration::from_millis(20),
                Duration::from_millis(30),
                std::future::pending::<()>(),
                std::future::pending::<()>(),
                |_: &'static str| std::future::pending::<()>(),
            ),
        )
        .await
        .expect("cancel delivery grace must bound the wait");
        assert_eq!(out2, None);

        // Error text explicitly warns against blind side-effecting retries.
        let msg = tool_timeout_message("mcp_srv_t_123456");
        assert!(msg.contains("60s"), "{msg}");
        assert!(msg.contains("TOOL_TIMEOUT"), "{msg}");
        assert!(msg.contains("已请求取消"), "{msg}");
        assert!(msg.contains("notifications/cancelled"), "{msg}");
        assert!(msg.contains("避免盲目重复有副作用调用"), "{msg}");
        assert_eq!(MCP_CALL_TIMEOUT_SECS, 60);
    }

    #[tokio::test(start_paused = true)]
    async fn external_cancel_runs_hook_and_returns_none_promptly() {
        // Cancel wins long before a 60s timeout; hook receives "cancelled by user"
        // and is awaited, and the response future is dropped without returning it.
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let r2 = Arc::clone(&reasons);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let sender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(());
        });
        let out = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_timeout_and_cancel(
                Duration::from_secs(60),
                Duration::from_secs(5),
                std::future::pending::<i32>(),
                async move {
                    let _ = rx.await;
                },
                move |reason: &'static str| async move {
                    r2.lock().unwrap().push(reason);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                },
            ),
        )
        .await
        .expect("external cancel must terminate promptly, well before the 60s timeout");
        sender.await.unwrap();
        assert_eq!(out, None);
        assert_eq!(*reasons.lock().unwrap(), vec!["cancelled by user"]);

        // A wedged cancel transport on external cancel is still bounded by grace.
        let reasons2 = Arc::new(Mutex::new(Vec::new()));
        let r3 = Arc::clone(&reasons2);
        let out2 = tokio::time::timeout(
            Duration::from_secs(2),
            run_with_timeout_and_cancel(
                Duration::from_secs(60),
                Duration::from_millis(50),
                std::future::pending::<()>(),
                std::future::ready(()),
                move |reason: &'static str| {
                    r3.lock().unwrap().push(reason);
                    std::future::pending::<()>()
                },
            ),
        )
        .await
        .expect("cancel delivery grace must bound external-cancel delivery");
        assert_eq!(out2, None);
        assert_eq!(*reasons2.lock().unwrap(), vec!["cancelled by user"]);

        // Distinguishable user-facing message (not phrased as a timeout).
        let msg = tool_cancelled_message("mcp_srv_t_123456");
        assert!(msg.contains("工具调用已被用户取消"), "{msg}");
        assert!(msg.contains("notifications/cancelled"), "{msg}");
        assert!(msg.contains("避免盲目重复有副作用调用"), "{msg}");
        assert!(!msg.contains("TOOL_TIMEOUT"), "{msg}");
    }

    #[test]
    fn tool_is_error_maps_to_err_matching_dispatch_convention() {
        let mut ok_res = rmcp::model::CallToolResult::success(vec![]);
        ok_res.structured_content = Some(json!({"ok": true}));
        let out = map_call_tool_response("mcp_t", rmcp::model::CallToolResponse::Complete(ok_res));
        assert!(out.is_ok(), "{out:?}");
        assert!(out.unwrap().contains("true"));

        let mut err_res = rmcp::model::CallToolResult::success(vec![]);
        err_res.structured_content = Some(json!({"reason": "boom"}));
        err_res.is_error = Some(true);
        let out = map_call_tool_response("mcp_t", rmcp::model::CallToolResponse::Complete(err_res));
        let err = out.expect_err("isError=true must map to Err");
        assert!(err.contains("MCP 工具返回错误"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    #[tokio::test]
    async fn pagination_normal_multi_page_completes() {
        let requested = Arc::new(Mutex::new(Vec::new()));
        let r2 = Arc::clone(&requested);
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            collect_paginated_tools(20, 256, move |cursor| {
                r2.lock().unwrap().push(cursor.clone());
                let out = match cursor.as_deref() {
                    None => (
                        vec![
                            remote_tool("t0", "d", json!({})),
                            remote_tool("t1", "d", json!({})),
                        ],
                        Some("c1".to_string()),
                    ),
                    Some("c1") => (
                        vec![remote_tool("t2", "d", json!({}))],
                        Some("c2".to_string()),
                    ),
                    Some("c2") => (vec![remote_tool("t3", "d", json!({}))], None),
                    other => panic!("unexpected cursor {other:?}"),
                };
                async move { Ok::<_, String>(out) }
            }),
        )
        .await
        .expect("normal pagination must not hang")
        .expect("normal pagination succeeds");
        let names: Vec<&str> = res.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, ["t0", "t1", "t2", "t3"]);
        assert_eq!(
            &*requested.lock().unwrap(),
            &vec![None, Some("c1".to_string()), Some("c2".to_string())]
        );

        // Empty string next_cursor treated as end of pages.
        let once = collect_paginated_tools(20, 256, |_| async {
            Ok::<_, String>((vec![remote_tool("only", "d", json!({}))], Some("".into())))
        })
        .await
        .unwrap();
        assert_eq!(once.len(), 1);
    }

    #[tokio::test]
    async fn pagination_fixed_cursor_and_cycles_fail_closed_immediately() {
        // Fixed cursor: stops at 2 fetches, Err (no partial Ok list).
        let fetches = Arc::new(Mutex::new(0usize));
        let f2 = Arc::clone(&fetches);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            collect_paginated_tools(20, 256, move |_cursor| {
                *f2.lock().unwrap() += 1;
                async move {
                    Ok::<_, String>((
                        vec![
                            remote_tool("a", "d", json!({})),
                            remote_tool("b", "d", json!({})),
                        ],
                        Some("fixed-cursor".to_string()),
                    ))
                }
            }),
        )
        .await
        .expect("fixed cursor must terminate immediately, never spin")
        .expect_err("fixed cursor loop must fail closed");
        assert!(err.contains("游标重复"), "{err}");
        assert_eq!(*fetches.lock().unwrap(), 2);

        // A -> B -> A ring: stops after fetching None, A, B (3 fetches) and does
        // NOT issue a 4th fetch for the repeated A cursor.
        let requested = Arc::new(Mutex::new(Vec::new()));
        let r2 = Arc::clone(&requested);
        let err2 = tokio::time::timeout(
            Duration::from_secs(2),
            collect_paginated_tools(20, 256, move |cursor| {
                let next = match cursor.as_deref() {
                    None => Some("A".to_string()),
                    Some("A") => Some("B".to_string()),
                    Some("B") => Some("A".to_string()),
                    other => Some(format!("unexpected-{other:?}")),
                };
                r2.lock().unwrap().push(cursor);
                async move { Ok::<_, String>((vec![remote_tool("x", "d", json!({}))], next)) }
            }),
        )
        .await
        .expect("A->B->A cycle must terminate immediately")
        .expect_err("A->B->A cycle must return Err");
        assert!(err2.contains("游标重复"), "{err2}");
        assert_eq!(
            &*requested.lock().unwrap(),
            &vec![None, Some("A".to_string()), Some("B".to_string())]
        );
    }

    #[tokio::test]
    async fn pagination_page_and_tool_limits_terminate_without_overextending() {
        // Unique cursors forever -> stops at max_pages (never fetches page max_pages+1).
        let fetches = Arc::new(Mutex::new(0usize));
        let f2 = Arc::clone(&fetches);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            collect_paginated_tools(20, 256, move |_cursor| {
                let mut n = f2.lock().unwrap();
                *n += 1;
                let page_no = *n;
                async move {
                    Ok::<_, String>((
                        vec![remote_tool("t", "d", json!({}))],
                        Some(format!("unique-cursor-{page_no}")),
                    ))
                }
            }),
        )
        .await
        .expect("endless fresh cursors must stop at page cap")
        .expect_err("more than max_pages must fail closed");
        assert!(err.contains("20") && err.contains("页"), "{err}");
        assert_eq!(*fetches.lock().unwrap(), 20);

        // max_pages = 0 -> zero fetches, immediate Err.
        let zero_fetches = Arc::new(Mutex::new(0usize));
        let z2 = Arc::clone(&zero_fetches);
        let z_err = collect_paginated_tools(0, 10, move |_| {
            *z2.lock().unwrap() += 1;
            async { Ok::<_, String>((Vec::new(), None)) }
        })
        .await;
        assert!(z_err.is_err());
        assert_eq!(*zero_fetches.lock().unwrap(), 0);

        // Cumulative tool cap: 30 + 30 > 50 -> Err on page 2 (2 fetches total).
        let tool_fetches = Arc::new(Mutex::new(0usize));
        let t2 = Arc::clone(&tool_fetches);
        let t_err = tokio::time::timeout(
            Duration::from_secs(2),
            collect_paginated_tools(20, 50, move |_cursor| {
                *t2.lock().unwrap() += 1;
                async move {
                    let batch: Vec<_> = (0..30)
                        .map(|i| remote_tool(&format!("t{i}"), "d", json!({})))
                        .collect();
                    Ok::<_, String>((batch, Some("next-page".to_string())))
                }
            }),
        )
        .await
        .expect("tool cap must terminate promptly")
        .expect_err("60 tools under max_tools=50 must fail closed");
        assert!(t_err.contains("工具数量超过"), "{t_err}");
        assert_eq!(*tool_fetches.lock().unwrap(), 2);

        // Exact max_tools on a final page is allowed; max_tools+1 on one page is Err.
        let exact: Vec<rmcp::model::Tool> = (0..50)
            .map(|i| remote_tool(&format!("t{i}"), "d", json!({})))
            .collect();
        let e_vec = exact.clone();
        let ok = collect_paginated_tools(20, 50, move |_| {
            let b = e_vec.clone();
            async move { Ok::<_, String>((b, None)) }
        })
        .await
        .unwrap();
        assert_eq!(ok.len(), 50);

        let too_many: Vec<rmcp::model::Tool> = (0..51)
            .map(|i| remote_tool(&format!("t{i}"), "d", json!({})))
            .collect();
        let one_fetch = Arc::new(Mutex::new(0usize));
        let o2 = Arc::clone(&one_fetch);
        let one_err = collect_paginated_tools(20, 50, move |_| {
            *o2.lock().unwrap() += 1;
            let b = too_many.clone();
            async move { Ok::<_, String>((b, None)) }
        })
        .await;
        assert!(one_err.is_err());
        assert_eq!(*one_fetch.lock().unwrap(), 1);

        // Exactly max_tools but server promises another page -> fail closed.
        let more_err = collect_paginated_tools(20, 50, move |_| {
            let b = exact.clone();
            async move { Ok::<_, String>((b, Some("more".into()))) }
        })
        .await;
        assert!(more_err.is_err());
    }
}

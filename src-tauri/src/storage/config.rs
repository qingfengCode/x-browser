//! LLM provider configuration.
//!
//! A provider speaks the OpenAI chat protocol (`/chat/completions`) — the
//! one wire format this build supports; it covers OpenAI, 智谱 GLM, DeepSeek
//! and Ollama, all of which implement the same shape. API keys live only in
//! Rust state and on disk via tauri-plugin-store — never sent to the
//! frontend.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_store::{Store, StoreExt};

/// Shared store filename used by all storage modules.
pub const STORE_FILE: &str = "settings.json";

/// Serializes settings write paths. Each writer mutates the in-memory mirror,
/// then serializes a snapshot to disk; without a lock two writers (e.g. the
/// async `apply_mcp_server` on a worker thread and the sync `save_settings`
/// on the main thread) can interleave and the later snapshot silently
/// overwrites the earlier change (lost update).
use super::STORE_WRITE_LOCK;

/// Open the shared store, if available.
pub(crate) fn open_store(app: &AppHandle) -> Option<std::sync::Arc<Store<tauri::Wry>>> {
    app.store(STORE_FILE).ok()
}

/// The wire format a provider speaks. Only the OpenAI chat protocol remains;
/// the field is kept (serialized as `"openai"`) so old configs — including
/// ones saved with `"format": "anthropic"` by earlier builds — still
/// deserialize: `#[serde(other)]` maps any other value to Openai instead of
/// failing the whole Settings parse (a parse failure used to silently reset
/// EVERYTHING to defaults, wiping all provider keys on the next save).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    /// OpenAI `/v1/chat/completions`. Also works for 智谱 GLM, DeepSeek and
    /// Ollama.
    #[serde(other)]
    Openai,
}

/// Per-provider chain-of-thought (thinking) mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ThinkingMode {
    /// Ask the model to think before answering (GLM `thinking.type=enabled`,
    /// Qwen/DashScope `enable_thinking=true`).
    On,
    /// Ask the model NOT to think (GLM `thinking.type=disabled`, Qwen/
    /// DashScope `enable_thinking=false`) — cheaper/faster for hybrid models.
    Off,
    /// Follow the endpoint's default: no thinking parameter is sent at all.
    /// The only safe choice for strict servers that reject unknown fields
    /// (e.g. OpenAI itself, whose thinking behaviour is not switchable).
    /// Last variant + `serde(other)` so unknown saved values fall back here.
    #[serde(other)]
    #[default]
    Auto,
}

/// User-facing settings for a single LLM provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderConfig {
    /// Display name, e.g. "智谱 GLM".
    pub name: String,
    /// Which wire protocol to use.
    pub format: ApiFormat,
    /// Base URL up to (not including) the chat path, e.g.
    /// `https://open.bigmodel.cn/api/paas/v4` for GLM or
    /// `https://api.openai.com/v1`.
    pub base_url: String,
    /// API key (kept server-side).
    pub api_key: String,
    /// Default model id, e.g. `glm-4-plus` / `gpt-4o`.
    pub model: String,
    /// Max tool-call rounds per user message in agent chat (also overrides the
    /// auto/autonomous step limits when set). 0 = use the built-in default.
    #[serde(default)]
    pub max_rounds: u32,
    /// Max output tokens per request. 0 = use the built-in default (8192).
    #[serde(default)]
    pub max_output_tokens: u32,
    /// Context window size in tokens. When set (>0), request histories that
    /// exceed ~85% of it are trimmed (oldest plain messages dropped first).
    /// 0 = use the built-in default window (184k).
    #[serde(default)]
    pub context_length: u32,
    /// Request timeout in seconds. Applies to the total request timeout for
    /// non-streaming calls and the read (idle) timeout for streaming ones
    /// (between-token stalls). 0 = built-in default (300s).
    #[serde(default)]
    pub request_timeout: u32,
    /// Whether the model accepts image input (multi-modal). Screenshot/human
    /// agent modes and the screenshot tool are unavailable for non-multimodal
    /// models. Missing in old saved configs = treated as true (preserves
    /// existing setups); new providers default to false until ticked.
    #[serde(default = "default_multimodal")]
    pub multimodal: bool,
    /// Whether the model should think (reason) before answering. `Auto`
    /// (missing in old configs) sends no parameter and keeps the endpoint's
    /// default behaviour.
    #[serde(default)]
    pub thinking: ThinkingMode,
}

/// Old configs predate the multimodal flag — assume capable so existing
/// vision setups keep working until the user opts out.
fn default_multimodal() -> bool {
    true
}

/// A configured external MCP server (web search, fetch, …) whose tools the
/// agent's MCP mode merges into its own tool set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    /// Display name, e.g. "web-search". Also used to namespace tool names
    /// (`mcp_<name>_<tool>`) so multiple servers never collide.
    pub name: String,
    /// Streamable HTTP endpoint, e.g. `http://127.0.0.1:16699/mcp`.
    pub url: String,
    /// Optional bearer token for authenticated servers (kept server-side).
    #[serde(default)]
    pub api_key: String,
}

/// Settings for the local MCP server (this browser acting as an MCP server
/// for external AI clients). Persisted inside `Settings.mcp_server`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerSettings {
    /// Whether the local MCP server should be running. Off by default; the
    /// server is only started when the user explicitly enables it in Settings.
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
    /// IP address to bind to (e.g. "127.0.0.1" for localhost only, "0.0.0.0"
    /// to accept LAN connections). Defaults to 127.0.0.1.
    #[serde(default = "default_mcp_host")]
    pub host: String,
    /// TCP port to listen on.
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    /// Bearer token required for requests. Auto-generated on first enable;
    /// empty = no auth required (only meaningful when the token was cleared
    /// explicitly by the user).
    #[serde(default)]
    pub api_key: String,
    /// Which tools the MCP server exposes to external clients. Empty = ALL
    /// tools (keeps pre-upgrade configs and old clients working). Names must
    /// match `tool_names()` in `mcp/server.rs` (derived from the tool
    /// registry); unknown names are ignored.
    #[serde(default)]
    pub exposed_tools: Vec<String>,
    /// Execution mode for mutating MCP tool calls: auto (default — no gate,
    /// today's behavior), manual (every mutating tool confirms via the
    /// browser dialog), whitelist (tools in `auto_approve_tools` run, the
    /// rest confirm). See `agent::exec_mode`.
    #[serde(default)]
    pub exec_mode: crate::agent::exec_mode::ExecutionMode,
    /// Tools that run without confirmation under whitelist mode. Names use
    /// the MCP surface (`click_element`, …).
    #[serde(default)]
    pub auto_approve_tools: Vec<String>,
}

/// Agent execution-mode settings (default mode + the whitelist shared by
/// agent runs). Persisted inside `Settings.agent_exec`; the per-run picker in
/// the AI sidebar overrides the mode for that run.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AgentExecSettings {
    /// Default mode for agent runs (per-run picker overrides).
    #[serde(default)]
    pub mode: crate::agent::exec_mode::ExecutionMode,
    /// Tools exempt from confirmation under whitelist mode. Names use the
    /// agent surface (`click`, `fill`, …).
    #[serde(default)]
    pub auto_approve: Vec<String>,
}

/// Default MCP server host. Source of truth for both the settings default and
/// the endpoint URL built in mcp.rs.
pub const DEFAULT_MCP_HOST: &str = "127.0.0.1";

/// Default MCP server port. Source of truth for both the settings default and
/// the endpoint URL built in mcp.rs.
pub const DEFAULT_MCP_PORT: u16 = 16699;

fn default_mcp_enabled() -> bool {
    false
}

fn default_mcp_host() -> String {
    DEFAULT_MCP_HOST.to_string()
}

fn default_mcp_port() -> u16 {
    DEFAULT_MCP_PORT
}

impl Default for McpServerSettings {
    fn default() -> Self {
        Self {
            enabled: default_mcp_enabled(),
            host: default_mcp_host(),
            port: default_mcp_port(),
            api_key: String::new(),
            exec_mode: Default::default(),
            auto_approve_tools: Vec::new(),
            exposed_tools: Vec::new(),
        }
    }
}

/// Proxy mode for browser tabs (WebView2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    /// Follow the OS / WebView2 default (no extra browser args).
    System,
    /// Direct connection, ignores system proxy settings.
    Off,
    /// Use the manual proxy server below.
    Manual,
}

/// Proxy configuration for browser tabs. Only applies to *newly created*
/// tabs — Chromium/WebView2 fix the proxy at webview creation time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySettings {
    #[serde(default = "default_proxy_mode")]
    pub mode: ProxyMode,
    /// Proxy scheme: "http" or "socks5".
    #[serde(default = "default_proxy_scheme")]
    pub scheme: String,
    /// Proxy host (ignored unless mode == Manual).
    #[serde(default)]
    pub host: String,
    /// Proxy port (ignored unless mode == Manual).
    #[serde(default = "default_proxy_port")]
    pub port: u16,
}

fn default_proxy_mode() -> ProxyMode {
    ProxyMode::System
}

fn default_proxy_scheme() -> String {
    "http".to_string()
}

fn default_proxy_port() -> u16 {
    7890
}

impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            mode: default_proxy_mode(),
            scheme: default_proxy_scheme(),
            host: String::new(),
            port: default_proxy_port(),
        }
    }
}

/// Top-level settings persisted to disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// The currently active provider key.
    pub active: Option<String>,
    /// All configured providers keyed by id.
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
    /// Search engine URL template, e.g. `https://www.google.com/search?q={}`.
    /// `{}` or `%s` is replaced by the encoded query; empty => Bing.
    #[serde(default)]
    pub search_engine_url: Option<String>,
    /// External MCP servers (key → config) for the agent's MCP mode.
    #[serde(default)]
    pub mcp_servers: std::collections::BTreeMap<String, McpServerConfig>,
    /// Local MCP server settings (this browser as an MCP server).
    #[serde(default)]
    pub mcp_server: McpServerSettings,
    /// Proxy configuration for browser tabs (applies to new tabs).
    #[serde(default)]
    pub proxy: ProxySettings,
    /// Workspace directory for the script panel (scripts + data files).
    /// Unset until the user picks a folder in the script panel.
    #[serde(default)]
    pub workspace_dir: Option<String>,
    /// Agent execution-mode defaults (mode + whitelist).
    #[serde(default)]
    pub agent_exec: AgentExecSettings,
}

const SETTINGS_KEY: &str = "llm";

fn load_raw(app: &AppHandle) -> Settings {
    let store = match open_store(app) {
        Some(s) => s,
        None => return Settings::default(),
    };
    match store.get(SETTINGS_KEY) {
        Some(v) => match serde_json::from_value::<Settings>(v.clone()) {
            Ok(s) => s,
            Err(e) => {
                // The `llm` value failed to parse (type drift across versions,
                // a truncated write, …). Returning defaults silently used to
                // WIPE the user's whole config on the next save — every
                // provider key gone while the rest of the file was intact.
                // Back the unparseable snapshot up next to the store first so
                // it can be recovered manually, then fall back to defaults.
                backup_corrupt_value(app, &v, &e.to_string());
                Settings::default()
            }
        },
        None => Settings::default(),
    }
}

/// Dump an unparseable `llm` value to `settings-corrupt-<ts>.json` in the
/// app's config dir (best-effort — a backup failure must not block startup).
fn backup_corrupt_value(app: &AppHandle, v: &serde_json::Value, reason: &str) {
    eprintln!(
        "[settings] llm value failed to parse ({}); backed up before reset",
        reason
    );
    let Ok(dir) = app.path().app_config_dir() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("settings-corrupt-{}.json", ts));
    let body = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    let _ = std::fs::write(&path, body);
}

fn save_raw(app: &AppHandle, settings: &Settings) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    let value = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    store.set(SETTINGS_KEY, value);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Shared in-memory mirror of settings, kept in sync with the store.
pub struct SettingsState(pub parking_lot::Mutex<Settings>);

impl Default for SettingsState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsState {
    pub fn new() -> Self {
        Self(parking_lot::Mutex::new(Settings::default()))
    }
}

/// Initialize the in-memory mirror from disk at startup.
pub fn init_settings(app: &AppHandle) {
    let loaded = load_raw(app);
    if let Some(state) = app.try_state::<SettingsState>() {
        *state.0.lock() = loaded;
    }
}

// --- Tauri commands ---------------------------------------------------------

/// Return all providers (with empty api_key field, for safety) and the active id.
/// We send back the provider list but scrub API keys to avoid leaking them to
/// the frontend UI; keys are only ever used server-side.
#[tauri::command]
pub fn get_settings(state: State<'_, SettingsState>) -> SettingsView {
    let s = state.0.lock();
    let mut providers = std::collections::BTreeMap::new();
    for (k, v) in s.providers.iter() {
        let mut scrubbed = v.clone();
        scrubbed.api_key = if v.api_key.is_empty() {
            String::new()
        } else {
            KEY_SENTINEL.to_string()
        };
        providers.insert(k.clone(), scrubbed);
    }
    // Same scrubbing for external MCP server keys.
    let mut mcp_servers = std::collections::BTreeMap::new();
    for (k, v) in s.mcp_servers.iter() {
        let mut scrubbed = v.clone();
        scrubbed.api_key = if v.api_key.is_empty() {
            String::new()
        } else {
            KEY_SENTINEL.to_string()
        };
        mcp_servers.insert(k.clone(), scrubbed);
    }
    // The local MCP server token is intentionally NOT scrubbed: the settings
    // UI shows it in plaintext so it can be copied into the client config
    // template (it is already visible in the generated configJson anyway).
    let mcp_server = s.mcp_server.clone();
    SettingsView {
        active: s.active.clone(),
        providers,
        search_engine_url: s.search_engine_url.clone(),
        mcp_servers,
        mcp_server,
        proxy: s.proxy.clone(),
    }
}

/// Placeholder the frontend sees instead of a real key (see `save_settings`).
/// `pub(crate)` so commands like `test_provider` can resolve it back to the
/// stored key before using the config.
pub(crate) const KEY_SENTINEL: &str = "••••••";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub active: Option<String>,
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
    pub search_engine_url: Option<String>,
    pub mcp_servers: std::collections::BTreeMap<String, McpServerConfig>,
    pub mcp_server: McpServerSettings,
    pub proxy: ProxySettings,
}

/// The agent execution-mode defaults (mode + whitelist), read by run entry
/// points when resolving a run's confirmation policy.
pub fn agent_exec_settings(app: &AppHandle) -> AgentExecSettings {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().agent_exec.clone())
        .unwrap_or_default()
}

/// Update the local MCP server settings in memory and persist them. A token
/// that is still the scrubbed sentinel ("••••••") keeps the existing value.
pub fn set_mcp_server_settings(app: &AppHandle, mut cfg: McpServerSettings) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let mut current = state.0.lock();
    if cfg.api_key == KEY_SENTINEL {
        cfg.api_key = current.mcp_server.api_key.clone();
    }
    if cfg.port == 0 {
        return Err("端口无效 (1-65535)".into());
    }
    if cfg.host.trim().is_empty() {
        return Err("监听地址不能为空".into());
    }
    current.mcp_server = cfg.clone();
    let to_save = current.clone();
    drop(current);
    save_raw(app, &to_save)
}

/// Persist the workspace directory (script panel) in memory and on disk.
pub fn set_workspace_dir(app: &AppHandle, dir: String) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let mut current = state.0.lock();
    current.workspace_dir = Some(dir);
    let to_save = current.clone();
    drop(current);
    save_raw(app, &to_save)
}

/// Save the full settings object from the frontend. API keys: if a provider's
/// key is the scrubbed sentinel ("••••••"), keep the existing one on disk.
///
/// Async + spawn_blocking: this rewrites the whole settings JSON, and as a
/// sync command it ran on the MAIN thread — a slow/antivirus-scanned disk
/// froze the UI mid-save.
#[tauri::command]
pub async fn save_settings(app: AppHandle, settings: Settings) -> Result<(), crate::error::AppError> {
    tauri::async_runtime::spawn_blocking(move || save_settings_inner(&app, settings))
        .await
        .map_err(crate::error::AppError::from)?
        .map_err(crate::error::AppError::from)
}

fn save_settings_inner(app: &AppHandle, settings: Settings) -> Result<(), String> {
    let state = app.state::<SettingsState>();
    let _guard = STORE_WRITE_LOCK.lock();
    let mut current = state.0.lock();
    // Preserve API keys that the UI scrubbed.
    for (k, v) in settings.providers.iter() {
        if v.api_key == KEY_SENTINEL {
            if let Some(existing) = current.providers.get(k) {
                let mut fixed = v.clone();
                fixed.api_key = existing.api_key.clone();
                current.providers.insert(k.clone(), fixed);
                continue;
            }
        }
        current.providers.insert(k.clone(), v.clone());
    }
    // Same for MCP server keys.
    for (k, v) in settings.mcp_servers.iter() {
        if v.api_key == KEY_SENTINEL {
            if let Some(existing) = current.mcp_servers.get(k) {
                let mut fixed = v.clone();
                fixed.api_key = existing.api_key.clone();
                current.mcp_servers.insert(k.clone(), fixed);
                continue;
            }
        }
        current.mcp_servers.insert(k.clone(), v.clone());
    }
    // Entries the frontend removed must actually be deleted — previously a
    // "deleted" provider / MCP server (including its API key) stayed in
    // memory and on disk forever, only to reappear after a restart.
    current
        .providers
        .retain(|k, _| settings.providers.contains_key(k));
    current
        .mcp_servers
        .retain(|k, _| settings.mcp_servers.contains_key(k));
    current.active = settings.active.clone();
    // Non-secret scalar settings are written straight through — previously
    // these were silently dropped, so search-engine / proxy changes "saved"
    // but never took effect.
    current.search_engine_url = settings.search_engine_url.clone();
    current.proxy = settings.proxy.clone();
    // Same key-preservation for the local MCP server token. Validate host/port
    // here too: the dedicated set_mcp_server_settings command rejects invalid
    // values, but this bulk path used to write them through — a port 0 would
    // bind ":0" (a random port) while the UI kept showing the old one.
    let mut next_mcp = settings.mcp_server.clone();
    if next_mcp.port == 0 {
        // Fall back to the last valid port, then to the built-in default —
        // never port 1 (max(1) on a corrupt 0).
        next_mcp.port = if current.mcp_server.port > 0 {
            current.mcp_server.port
        } else {
            McpServerSettings::default().port
        };
    }
    if next_mcp.host.trim().is_empty() {
        next_mcp.host = if !current.mcp_server.host.trim().is_empty() {
            current.mcp_server.host.clone()
        } else {
            McpServerSettings::default().host
        };
    }
    if next_mcp.api_key == KEY_SENTINEL {
        // Never persist the scrubbed placeholder as the real token.
        next_mcp.api_key = current.mcp_server.api_key.clone();
    }
    current.mcp_server = next_mcp;
    let to_save = current.clone();
    drop(current);
    save_raw(app, &to_save)?;
    // The sidebar (and any other window) keeps its own store snapshot — tell
    // every window to reload so a provider/model/proxy change applies
    // everywhere, not just in the window that saved it.
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

/// Look up the active provider config (with real API key) for backend use.
pub fn active_provider(app: &AppHandle) -> Option<ProviderConfig> {
    let state = app.try_state::<SettingsState>()?;
    let s = state.0.lock();
    let active = s.active.as_ref()?;
    s.providers.get(active).cloned()
}

/// Look up a specific provider by id (with real API key). Used by the runtime
/// model selector so a chat/agent call can target a chosen provider without
/// mutating the global `active` field.
pub fn provider_by_id(app: &AppHandle, id: &str) -> Option<ProviderConfig> {
    let state = app.try_state::<SettingsState>()?;
    let s = state.0.lock();
    s.providers.get(id).cloned()
}

/// The configured search-engine URL template (empty string if unset -> caller
/// falls back to Bing). Used by `resolve_input` for bare search terms.
pub fn search_template(app: &AppHandle) -> String {
    app.try_state::<SettingsState>()
        .and_then(|s| s.0.lock().search_engine_url.clone())
        .unwrap_or_default()
}

/// All configured external MCP servers (with real keys) for backend use.
/// Returns (id, config) pairs.
pub fn mcp_servers(app: &AppHandle) -> Vec<(String, McpServerConfig)> {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_servers.clone())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

//! LLM provider configuration.
//!
//! A provider is identified by an API format (`openai` covers OpenAI, 智谱 GLM,
//! and Ollama since they all implement the OpenAI `/chat/completions` shape;
//! `anthropic` is Claude's `v1/messages`). API keys live only in Rust state and
//! on disk via tauri-plugin-store — never sent to the frontend.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_store::{Store, StoreExt};

/// Shared store filename used by all storage modules.
pub const STORE_FILE: &str = "settings.json";

/// Open the shared store, if available.
pub(crate) fn open_store(app: &AppHandle) -> Option<std::sync::Arc<Store<tauri::Wry>>> {
    app.store(STORE_FILE).ok()
}

/// The wire format a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    /// OpenAI `/v1/chat/completions`. Also works for 智谱 GLM and Ollama.
    Openai,
    /// Anthropic `/v1/messages`.
    Anthropic,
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
    /// Default model id, e.g. `glm-4-plus` / `gpt-4o` / `claude-3-5-sonnet`.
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
    /// 0 = send histories as-is.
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
}

const SETTINGS_KEY: &str = "llm";

fn load_raw(app: &AppHandle) -> Settings {
    let store = match open_store(app) {
        Some(s) => s,
        None => return Settings::default(),
    };
    store
        .get(SETTINGS_KEY)
        .and_then(|v| serde_json::from_value::<Settings>(v).ok())
        .unwrap_or_default()
}

fn save_raw(app: &AppHandle, settings: &Settings) -> Result<(), String> {
    let store = open_store(app).ok_or("store unavailable")?;
    let value = serde_json::to_value(settings).map_err(|e| e.to_string())?;
    store.set(SETTINGS_KEY, value);
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Shared in-memory mirror of settings, kept in sync with the store.
pub struct SettingsState(pub std::sync::Mutex<Settings>);

impl SettingsState {
    pub fn new() -> Self {
        Self(std::sync::Mutex::new(Settings::default()))
    }
}

/// Initialize the in-memory mirror from disk at startup.
pub fn init_settings(app: &AppHandle) {
    let loaded = load_raw(app);
    if let Some(state) = app.try_state::<SettingsState>() {
        *state.0.lock().unwrap() = loaded;
    }
}

// --- Tauri commands ---------------------------------------------------------

/// Return all providers (with empty api_key field, for safety) and the active id.
/// We send back the provider list but scrub API keys to avoid leaking them to
/// the frontend UI; keys are only ever used server-side.
#[tauri::command]
pub fn get_settings(state: State<'_, SettingsState>) -> SettingsView {
    let s = state.0.lock().unwrap();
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
    // And for the local MCP server token.
    let mut mcp_server = s.mcp_server.clone();
    mcp_server.api_key = if mcp_server.api_key.is_empty() {
        String::new()
    } else {
        KEY_SENTINEL.to_string()
    };
    SettingsView {
        active: s.active.clone(),
        providers,
        mcp_servers,
        mcp_server,
    }
}

/// Placeholder the frontend sees instead of a real key (see `save_settings`).
const KEY_SENTINEL: &str = "••••••";

#[derive(Serialize)]
pub struct SettingsView {
    pub active: Option<String>,
    pub providers: std::collections::BTreeMap<String, ProviderConfig>,
    pub mcp_servers: std::collections::BTreeMap<String, McpServerConfig>,
    pub mcp_server: McpServerSettings,
}

/// Update the local MCP server settings in memory and persist them. A token
/// that is still the scrubbed sentinel ("••••••") keeps the existing value.
pub fn set_mcp_server_settings(app: &AppHandle, mut cfg: McpServerSettings) -> Result<(), String> {
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let mut current = state.0.lock().unwrap();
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
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let mut current = state.0.lock().unwrap();
    current.workspace_dir = Some(dir);
    let to_save = current.clone();
    drop(current);
    save_raw(app, &to_save)
}

/// Save the full settings object from the frontend. API keys: if a provider's
/// key is the scrubbed sentinel ("••••••"), keep the existing one on disk.
#[tauri::command]
pub fn save_settings(
    app: AppHandle,
    state: State<'_, SettingsState>,
    settings: Settings,
) -> Result<(), String> {
    let mut current = state.0.lock().unwrap();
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
    current.active = settings.active.clone();
    // Non-secret scalar settings are written straight through — previously
    // these were silently dropped, so search-engine / proxy changes "saved"
    // but never took effect.
    current.search_engine_url = settings.search_engine_url.clone();
    current.proxy = settings.proxy.clone();
    // Same key-preservation for the local MCP server token.
    if settings.mcp_server.api_key != KEY_SENTINEL || current.mcp_server.api_key.is_empty() {
        current.mcp_server = settings.mcp_server.clone();
    } else {
        let mut keep = settings.mcp_server.clone();
        keep.api_key = current.mcp_server.api_key.clone();
        current.mcp_server = keep;
    }
    let to_save = current.clone();
    drop(current);
    save_raw(&app, &to_save)?;
    Ok(())
}

/// Look up the active provider config (with real API key) for backend use.
pub fn active_provider(app: &AppHandle) -> Option<ProviderConfig> {
    let state = app.try_state::<SettingsState>()?;
    let s = state.0.lock().unwrap();
    let active = s.active.as_ref()?;
    s.providers.get(active).cloned()
}

/// Look up a specific provider by id (with real API key). Used by the runtime
/// model selector so a chat/agent call can target a chosen provider without
/// mutating the global `active` field.
pub fn provider_by_id(app: &AppHandle, id: &str) -> Option<ProviderConfig> {
    let state = app.try_state::<SettingsState>()?;
    let s = state.0.lock().unwrap();
    s.providers.get(id).cloned()
}

/// The configured search-engine URL template (empty string if unset -> caller
/// falls back to Bing). Used by `resolve_input` for bare search terms.
pub fn search_template(app: &AppHandle) -> String {
    app.try_state::<SettingsState>()
        .and_then(|s| s.0.lock().unwrap().search_engine_url.clone())
        .unwrap_or_default()
}

/// All configured external MCP servers (with real keys) for backend use.
/// Returns (id, config) pairs.
pub fn mcp_servers(app: &AppHandle) -> Vec<(String, McpServerConfig)> {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().unwrap().mcp_servers.clone())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

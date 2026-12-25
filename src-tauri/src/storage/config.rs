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
///
/// Auto-save is disabled on purpose. The plugin's default debounced writer
/// (`fs::write` — truncate + write — running 100ms after any `set()`, outside
/// our lock) raced the explicit `save()` every storage module already performs
/// under `STORE_WRITE_LOCK`, and a kill / full disk / AV interruption during
/// either write leaves a truncated `settings.json`.
pub(crate) fn open_store(app: &AppHandle) -> Option<std::sync::Arc<Store<tauri::Wry>>> {
    // Once per process, before the plugin reads the file for the first time.
    if !STORE_QUARANTINE_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        quarantine_corrupt_store(app);
    }
    app.store_builder(STORE_FILE).disable_auto_save().build().ok()
}

static STORE_QUARANTINE_DONE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A truncated / unparseable `settings.json` must not be silently replaced by
/// an empty config: the plugin's loader swallows parse errors
/// (`let _ = store_inner.load()`), so the app would boot with EMPTY settings and
/// the first save would overwrite the only copy — providers, API keys, the
/// credential index (orphaning every keyring entry), bookmarks, templates,
/// procedures, site knowledge and the workspace dir. Move the file aside
/// (keeping the newest few) so the data survives and the app starts clean.
fn quarantine_corrupt_store(app: &AppHandle) {
    let Ok(dir) = app.path().app_data_dir() else {
        return;
    };
    let path = dir.join(STORE_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return; // no file yet, or unreadable — nothing to quarantine
    };
    if serde_json::from_str::<serde_json::Value>(&raw).is_ok_and(|v| v.is_object()) {
        return;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let backup = dir.join(format!(
        "{CORRUPT_BACKUP_PREFIX}{secs}{CORRUPT_BACKUP_SUFFIX}"
    ));
    match std::fs::rename(&path, &backup) {
        Ok(()) => {
            log::error!(
                "settings.json 无法解析（可能被截断），已另存为 {}；本次以默认配置启动",
                backup.display()
            );
            for (_, old) in corrupt_backups(&dir).into_iter().skip(CORRUPT_BACKUPS_KEEP) {
                let _ = std::fs::remove_file(old);
            }
        }
        Err(e) => log::error!("settings.json 无法解析，且另存失败: {e}"),
    }
}

/// The wire format a provider speaks. Only the OpenAI chat protocol remains;
/// the field is kept (serialized as `"openai"`) so old configs — including
/// ones saved with `"format": "anthropic"` by earlier builds — still
/// deserialize: `#[serde(other)]` maps any other value to Openai instead of
/// failing the whole Settings parse (a parse failure used to silently reset
/// EVERYTHING to defaults, wiping all provider keys on the next save).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiFormat {
    /// OpenAI `/v1/chat/completions`. Also works for 智谱 GLM, DeepSeek and
    /// Ollama.
    #[default]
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
    ///
    /// `name` / `base_url` / `api_key` / `model` default when absent: a
    /// provider saved without one of them (an older build, a hand-edited
    /// file) must not fail the WHOLE Settings parse — a parse failure drops
    /// every setting, keys included, on the next save (the documented
    /// ApiFormat / ThinkingMode incident).
    #[serde(default)]
    pub name: String,
    /// Which wire protocol to use.
    #[serde(default)]
    pub format: ApiFormat,
    /// Base URL up to (not including) the chat path, e.g.
    /// `https://open.bigmodel.cn/api/paas/v4` for GLM or
    /// `https://api.openai.com/v1`. Normalized + validated on save (see
    /// [`normalize_base_url`]).
    #[serde(default)]
    pub base_url: String,
    /// API key (kept server-side).
    #[serde(default)]
    pub api_key: String,
    /// Default model id, e.g. `glm-4-plus` / `gpt-4o`.
    #[serde(default)]
    pub model: String,
    /// Max tool-call rounds per user message in agent chat (also overrides the
    /// auto/autonomous step limits when set). 0 = use the built-in default
    /// (500).
    #[serde(default)]
    pub max_rounds: u32,
    /// Max output tokens per request. 0 = use the built-in default (32000;
    /// a provider that refuses it is sent 8192 instead — see
    /// `llm::openai::SAFE_MAX_TOKENS`).
    #[serde(default)]
    pub max_output_tokens: u32,
    /// Context window size in tokens. When set (>0), request histories that
    /// exceed ~85% of it are trimmed (oldest plain messages dropped first).
    /// 0 = use the built-in default window (500k).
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
    #[serde(default)]
    pub name: String,
    /// Streamable HTTP endpoint, e.g. `http://127.0.0.1:16699/mcp`.
    #[serde(default)]
    pub url: String,
    /// Optional bearer token for authenticated servers (kept server-side).
    #[serde(default)]
    pub api_key: String,
}

/// A saved skill snapshot exposed to external MCP clients. The frontend picks
/// skills from the local skill library and sends their current content in the
/// MCP settings, so the MCP server can serve them without reading localStorage.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpExposedSkill {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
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
    /// Saved skills exposed to external MCP clients (MCP prompts and the
    /// `load_skill` tool). Empty = no skills exposed.
    #[serde(default)]
    pub exposed_skills: Vec<McpExposedSkill>,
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
    /// Keep the MCP audit log across restarts by writing it to a JSONL file
    /// under the app data dir. Off = memory only (the default).
    #[serde(default)]
    pub audit_log_persist: bool,
    /// How many audit entries to retain in memory (and in the persisted file
    /// when enabled). Defaults to 100.
    #[serde(default = "default_audit_log_max_entries")]
    pub audit_log_max_entries: u32,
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

fn default_audit_log_max_entries() -> u32 {
    crate::mcp::DEFAULT_AUDIT_MAX_ENTRIES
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
            exposed_skills: Vec::new(),
            audit_log_persist: false,
            audit_log_max_entries: default_audit_log_max_entries(),
        }
    }
}

/// Proxy mode for browser tabs (WebView2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    /// Direct connection, ignores system proxy settings.
    Off,
    /// Use the manual proxy server below.
    Manual,
    /// Follow the OS / WebView2 default (no extra browser args). LAST variant
    /// on purpose: it carries `serde(other)`, so an unknown saved value (a
    /// downgrade, a hand-edited file) falls back here instead of failing the
    /// whole Settings parse.
    #[serde(other)]
    System,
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
    /// Agent execution-mode defaults (mode + whitelist). Written by
    /// `save_settings` (the frontend has always sent it), read back through
    /// `get_settings`.
    #[serde(default)]
    pub agent_exec: AgentExecSettings,
}

const SETTINGS_KEY: &str = "llm";

/// How many `settings-corrupt-*.json` snapshots to keep (see
/// [`write_corrupt_backup`]).
const CORRUPT_BACKUPS_KEEP: usize = 5;
const CORRUPT_BACKUP_PREFIX: &str = "settings-corrupt-";
const CORRUPT_BACKUP_SUFFIX: &str = ".json";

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
///
/// Retention: a value that stays corrupt is re-backed-up on EVERY launch, and
/// each file holds the whole unparseable settings object — API keys in
/// plaintext, same as the store it came from. So the same content is never
/// written twice and only the newest [`CORRUPT_BACKUPS_KEEP`] DISTINCT
/// snapshots are kept (older ones are deleted). The trade-off: a user who
/// needs to recover gets the last few corrupt states, not an unbounded pile
/// of per-launch duplicates; nothing is deleted while a snapshot is the only
/// copy of its content unless [`CORRUPT_BACKUPS_KEEP`] newer distinct ones
/// exist.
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
    let body = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    write_corrupt_backup(&dir, ts as i64, &body);
}

/// The `settings-corrupt-<secs>.json` snapshots in `dir`, newest first.
/// Only regular files with exactly that name shape are listed — the prune
/// below deletes nothing else.
fn corrupt_backups(dir: &std::path::Path) -> Vec<(i64, std::path::PathBuf)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(i64, std::path::PathBuf)> = read
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let secs = name
                .strip_prefix(CORRUPT_BACKUP_PREFIX)?
                .strip_suffix(CORRUPT_BACKUP_SUFFIX)?
                .parse()
                .ok()?;
            entry.file_type().ok()?.is_file().then(|| (secs, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    found
}

/// Write one snapshot (unless one of the kept ones already holds the same
/// content) and drop everything past [`CORRUPT_BACKUPS_KEEP`].
fn write_corrupt_backup(dir: &std::path::Path, secs: i64, body: &str) {
    let existing = corrupt_backups(dir);
    let already_saved = existing
        .iter()
        .take(CORRUPT_BACKUPS_KEEP)
        .any(|(_, path)| std::fs::read_to_string(path).is_ok_and(|text| text == body));
    if !already_saved {
        let _ = std::fs::write(
            dir.join(format!("{CORRUPT_BACKUP_PREFIX}{secs}{CORRUPT_BACKUP_SUFFIX}")),
            body,
        );
    }
    // Prune even on a skipped write: older builds accumulated one file per launch.
    for (_, path) in corrupt_backups(dir).into_iter().skip(CORRUPT_BACKUPS_KEEP) {
        let _ = std::fs::remove_file(path);
    }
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
    settings_view(&state.0.lock())
}

/// The frontend-facing copy of `s`: API keys replaced by the sentinel, every
/// non-secret section included.
fn settings_view(s: &Settings) -> SettingsView {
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
    // Agent execution-mode defaults carry no secrets: sent back as stored,
    // so the settings page edits the real values instead of its own defaults.
    let agent_exec = s.agent_exec.clone();
    SettingsView {
        active: s.active.clone(),
        providers,
        search_engine_url: s.search_engine_url.clone(),
        mcp_servers,
        mcp_server,
        proxy: s.proxy.clone(),
        agent_exec,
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
    /// Wire name `agentExec` (shape `{ mode, autoApprove }`) — the camelCase
    /// mirror of the Rust field, like every other key of this struct.
    pub agent_exec: AgentExecSettings,
}

/// The agent execution-mode defaults (mode + whitelist), read by run entry
/// points when resolving a run's confirmation policy.
pub fn agent_exec_settings(app: &AppHandle) -> AgentExecSettings {
    app.try_state::<SettingsState>()
        .map(|s| s.0.lock().agent_exec.clone())
        .unwrap_or_default()
}

/// Shortest bearer token the local MCP server accepts while ENABLED.
/// Auto-generated tokens are 2×UUIDv4 hex (64 chars); the endpoint can execute
/// arbitrary JS in tabs and inject OS-level keystrokes, so a guessable token is
/// a full browser takeover and a 1-character one was accepted until now. A
/// disabled server needs no token at all (the default config has none).
pub(crate) const MIN_MCP_TOKEN_LEN: usize = 32;

/// Validate + normalize the local MCP server settings: token strength (only
/// when the server is enabled), a usable port, and a listen address that can
/// actually be bound. Shared by the dedicated command and the bulk settings
/// save, so neither can persist a config the server cannot serve.
pub(crate) fn normalize_mcp_server(cfg: &mut McpServerSettings) -> Result<(), String> {
    if cfg.enabled && cfg.api_key.len() < MIN_MCP_TOKEN_LEN {
        return Err(format!(
            "MCP 令牌过短（至少 {} 个字符）。该接口可执行任意脚本并发送系统按键，请在「远程控制」中点击「重新生成」",
            MIN_MCP_TOKEN_LEN
        ));
    }
    if cfg.enabled
        && !cfg.api_key.chars().all(|c| c.is_ascii_graphic())
    {
        return Err(
            "MCP 令牌只能包含可见 ASCII 字符（不能有空格、换行或非 ASCII 字符）".into(),
        );
    }
    if cfg.port == 0 {
        return Err("端口无效 (1-65535)".into());
    }
    if cfg.audit_log_max_entries == 0 {
        cfg.audit_log_max_entries = crate::mcp::DEFAULT_AUDIT_MAX_ENTRIES;
    } else if cfg.audit_log_max_entries > crate::mcp::MAX_AUDIT_MAX_ENTRIES {
        return Err(format!(
            "审计日志保留条数无效（1-{}）",
            crate::mcp::MAX_AUDIT_MAX_ENTRIES
        ));
    }
    // Normalize exposed skills: at most 50 (same cap as the library), with
    // the same field limits the skill editor enforces.
    cfg.exposed_skills.truncate(50);
    for skill in &mut cfg.exposed_skills {
        skill.id = skill.id.trim().to_string();
        skill.name = skill.name.trim().chars().take(40).collect();
        skill.description = skill.description.trim().chars().take(200).collect();
        skill.content = skill.content.trim().chars().take(8000).collect();
    }
    cfg.exposed_skills.retain(|s| !s.id.is_empty());
    let host = cfg.host.trim().to_string();
    if host.is_empty() {
        return Err("监听地址不能为空".into());
    }
    // A bare IPv6 literal used to be pasted straight into `"{host}:{port}"`,
    // producing "::1:16699" — an unbindable string with a confusing error (and
    // an invalid client URL). Bracket it; anything else containing a colon is
    // not a host we can bind.
    if host.contains(':') && !host.starts_with('[') {
        if host.parse::<std::net::Ipv6Addr>().is_ok() {
            cfg.host = format!("[{}]", host);
        } else {
            return Err(format!("监听地址无效：{}（IPv6 地址请写成 [::1] 形式）", host));
        }
    } else if host.starts_with('[') {
        // Already bracketed: validate the contents are a real IPv6 literal
        // (reject "[::1", "[::1]:1234", "[not-ipv6]" before bind time).
        let valid = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok());
        if !valid {
            return Err(format!("监听地址无效：{}（IPv6 地址请写成 [::1] 形式）", host));
        }
        cfg.host = host;
    } else {
        cfg.host = host;
    }
    Ok(())
}

/// Switch the active provider and persist ONLY that field. The model picker
/// used to call the full `save_settings` path with its local Pinia snapshot,
/// which rolled back MCP tokens / exposed tools / provider keys changed in
/// another window. Returns Ok immediately when the provider is already active.
pub fn set_active_provider(app: &AppHandle, id: String) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let next = {
        let current = state.0.lock();
        if !current.providers.contains_key(&id) {
            return Err(format!("未知的模型配置：{}", id));
        }
        if current.active.as_deref() == Some(id.as_str()) {
            return Ok(());
        }
        let mut next = current.clone();
        next.active = Some(id);
        next
    };
    save_raw(app, &next)?;
    state.0.lock().active = next.active.clone();
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

/// Update the local MCP server settings in memory and persist them. A token
/// that is still the scrubbed sentinel ("••••••") keeps the existing value.
pub fn set_mcp_server_settings(app: &AppHandle, mut cfg: McpServerSettings) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    // Apply to a copy, persist FIRST, and only update the in-memory mirror
    // after the disk write succeeded. The old order left the new token /
    // exec-mode live in memory when persistence failed, while the caller saw
    // an error and no restart happened.
    let next = {
        let current = state.0.lock();
        if cfg.api_key == KEY_SENTINEL {
            cfg.api_key = current.mcp_server.api_key.clone();
        }
        normalize_mcp_server(&mut cfg)?;
        let mut next = current.clone();
        next.mcp_server = cfg;
        next
    };
    save_raw(app, &next)?;
    state.0.lock().mcp_server = next.mcp_server;
    Ok(())
}

/// Persist the workspace directory (script panel) in memory and on disk.
pub fn set_workspace_dir(app: &AppHandle, dir: String) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let next = {
        let current = state.0.lock();
        let mut next = current.clone();
        next.workspace_dir = Some(dir);
        next
    };
    save_raw(app, &next)?;
    state.0.lock().workspace_dir = next.workspace_dir;
    Ok(())
}

/// Save the full settings object from the frontend. API keys: if a provider's
/// key is the scrubbed sentinel ("••••••"), keep the existing one on disk.
/// Invalid values (unusable base URL, manual proxy without a usable
/// host/port) are rejected with `invalid_input` and change nothing.
///
/// Async + spawn_blocking: this rewrites the whole settings JSON, and as a
/// sync command it ran on the MAIN thread — a slow/antivirus-scanned disk
/// froze the UI mid-save.
#[tauri::command]
pub async fn save_settings(app: AppHandle, settings: Settings) -> Result<(), crate::error::AppError> {
    // The MCP server is the one setting whose "saved" state is not its
    // "applied" state: enabled/host/port need a listener restart while the
    // token is read live per request. Snapshot it so the save can apply what
    // it changed (see `mcp::apply_if_changed`).
    let mcp_before = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().mcp_server.clone())
        .unwrap_or_default();
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || save_settings_inner(&app2, settings))
        .await
        .map_err(crate::error::AppError::from)??;
    crate::mcp::apply_if_changed(app, mcp_before).await
}

/// Whether the external MCP server map changed in any id, URL or API key
/// (display-name-only edits are ignored by the client, so they keep approvals).
fn mcp_servers_changed(
    before: &std::collections::BTreeMap<String, McpServerConfig>,
    after: &std::collections::BTreeMap<String, McpServerConfig>,
) -> bool {
    before.len() != after.len()
        || before.iter().any(|(id, b)| {
            !after.get(id).is_some_and(|a| b.url == a.url && b.api_key == a.api_key)
        })
}

fn save_settings_inner(app: &AppHandle, settings: Settings) -> Result<(), crate::error::AppError> {
    let state = app.state::<SettingsState>();
    let _guard = STORE_WRITE_LOCK.lock();
    // Snapshot the mirror and release its lock BEFORE the disk write: the
    // temporary guard in `merged_settings(&state.0.lock(), …)` lived for the
    // whole statement, so every save held the mirror lock across
    // `save_raw` (store events + full file write) and the synchronous
    // `get_settings` command froze the UI on a slow disk / AV scan.
    // `STORE_WRITE_LOCK` still serializes all writers, so no update is lost.
    let current = state.0.lock().clone();
    let next = merged_settings(&current, settings, |merged| save_raw(app, merged))?;
    // External MCP server configs changed: previously cached first-use tool
    // approvals belong to the old server set/endpoints and must not carry over.
    if mcp_servers_changed(&current.mcp_servers, &next.mcp_servers) {
        crate::agent::mcp_client::clear_tool_approvals();
    }
    // The mirror follows the disk, not the other way round: a failed write
    // used to leave the new settings live until the next launch, where they
    // were gone again.
    *state.0.lock() = next;
    // The sidebar (and any other window) keeps its own store snapshot — tell
    // every window to reload so a provider/model/proxy change applies
    // everywhere, not just in the window that saved it.
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

/// The save path without the app handle, so its order can be tested: what the
/// page sent is validated, normalized and merged onto a COPY of `current`
/// (the mirror), that copy is handed to `save`, and only then returned as the
/// new mirror. A rejected merge never reaches `save`; a failed save yields no
/// new mirror. Merging into the mirror directly relied on every fallible step
/// of [`merge_settings`] staying ahead of its writes — one moved after them
/// and a rejected save left half of it applied.
fn merged_settings(
    current: &Settings,
    settings: Settings,
    save: impl FnOnce(&Settings) -> Result<(), String>,
) -> Result<Settings, crate::error::AppError> {
    let mut next = current.clone();
    merge_settings(&mut next, settings)?;
    save(&next).map_err(crate::error::AppError::from)?;
    Ok(next)
}

/// A provider as the settings page refers to it in an error: its display name,
/// plus the list key when the two differ — names are free text and two
/// providers can share one, the key is what tells them apart.
fn provider_label(id: &str, p: &ProviderConfig) -> String {
    let name = p.name.trim();
    if name.is_empty() || name == id {
        format!("「{id}」")
    } else {
        format!("「{name}」({id})")
    }
}

/// Normalize a provider base URL for storage: surrounding whitespace and
/// trailing slashes go, and a pasted full endpoint (`…/v1/chat/completions`)
/// is cut back to the API root the request builder appends the endpoint to —
/// kept verbatim it used to produce `…/chat/completions/chat/completions`.
/// What remains must be an http(s) URL with a host. The URL itself is never
/// echoed in the error: gateways sometimes carry a key in its query string.
pub(crate) fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    // The endpoint suffix ends the path; a query string or fragment comes
    // after it and stays as written.
    let split = trimmed.find(['?', '#']).unwrap_or(trimmed.len());
    let mut url = trimmed[..split].trim_end_matches('/').to_string();
    const ENDPOINT: &str = "/chat/completions";
    if url.to_ascii_lowercase().ends_with(ENDPOINT) {
        url.truncate(url.len() - ENDPOINT.len());
        url = url.trim_end_matches('/').to_string();
    }
    if url.is_empty() {
        return Err("不能为空".into());
    }
    let parsed = url::Url::parse(&url)
        .map_err(|_| "不是合法的 URL（应形如 https://api.openai.com/v1）".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().unwrap_or("").is_empty() {
        return Err("仅支持 http / https 地址".into());
    }
    Ok(format!("{url}{}", &trimmed[split..]))
}

/// The manual-proxy precondition of `proxy::webview_args`: there an unusable
/// host/port silently falls back to the system proxy, while the UI kept
/// showing "manual". Rejecting it here means what the page shows is what the
/// next tab uses.
fn validate_proxy(proxy: &ProxySettings) -> Result<(), crate::error::AppError> {
    if proxy.mode != ProxyMode::Manual {
        return Ok(());
    }
    let usable = !proxy.host.trim().is_empty()
        && proxy.port != 0
        && url::Host::parse(proxy.host.trim()).is_ok();
    if usable {
        Ok(())
    } else {
        Err(crate::error::AppError::invalid(
            "手动代理的主机或端口无效（主机须是 IP 或域名，端口 1-65535）",
        ))
    }
}

/// Fold the settings the frontend sent onto `current` (the in-memory mirror
/// of what is on disk): everything the page owns is overwritten, what it
/// must never carry is preserved. Every invalid value is rejected BEFORE
/// anything is written. Called on a copy by [`merged_settings`] — a rejected
/// save must leave the mirror exactly as it was.
fn merge_settings(
    current: &mut Settings,
    mut settings: Settings,
) -> Result<(), crate::error::AppError> {
    for (id, p) in settings.providers.iter_mut() {
        p.base_url = normalize_base_url(&p.base_url).map_err(|e| {
            crate::error::AppError::invalid(format!(
                "模型配置{} 的 Base URL 无效：{e}",
                provider_label(id, p)
            ))
        })?;
    }
    validate_proxy(&settings.proxy)?;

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
    // Same for the agent execution-mode defaults (default mode + whitelist).
    // The frontend has sent them all along; they were never written, so the
    // settings page's choice had no effect and came back as the default after
    // every reload.
    current.agent_exec = settings.agent_exec.clone();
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
    // Same validation the dedicated command applies, so the bulk save cannot
    // persist a listen address / token the server could never serve.
    normalize_mcp_server(&mut next_mcp).map_err(crate::error::AppError::invalid)?;
    current.mcp_server = next_mcp;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::exec_mode::ExecutionMode;
    use crate::error::AppErrorCode;

    #[test]
    fn external_mcp_server_changes_detected_only_for_connection_fields() {
        let mut map = std::collections::BTreeMap::new();
        map.insert("s1".into(), McpServerConfig {
            name: "A".into(), url: "https://a.example/mcp".into(), api_key: "k".into(),
        });
        let mut renamed = map.clone();
        renamed.get_mut("s1").unwrap().name = "B".into();
        assert!(!mcp_servers_changed(&map, &renamed), "display name edit keeps approvals");
        let mut url_edit = map.clone();
        url_edit.get_mut("s1").unwrap().url = "https://b.example/mcp".into();
        assert!(mcp_servers_changed(&map, &url_edit));
        let mut key_edit = map.clone();
        key_edit.get_mut("s1").unwrap().api_key = "k2".into();
        assert!(mcp_servers_changed(&map, &key_edit));
        assert!(mcp_servers_changed(&map, &std::collections::BTreeMap::new()));
        assert!(mcp_servers_changed(&std::collections::BTreeMap::new(), &map));
    }

    fn provider(base_url: &str) -> ProviderConfig {
        ProviderConfig {
            name: "p".into(),
            format: ApiFormat::Openai,
            base_url: base_url.into(),
            api_key: String::new(),
            model: "m".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    fn incoming(providers: &[(&str, &str)]) -> Settings {
        Settings {
            providers: providers
                .iter()
                .map(|(id, url)| (id.to_string(), provider(url)))
                .collect(),
            ..Settings::default()
        }
    }

    fn json_of(s: &Settings) -> serde_json::Value {
        serde_json::to_value(s).expect("settings serialize")
    }

    // --- agent execution-mode settings (#11) -----------------------------------

    #[test]
    fn settings_view_carries_agent_exec_under_its_camel_case_key() {
        let s = Settings {
            agent_exec: AgentExecSettings {
                mode: ExecutionMode::Whitelist,
                auto_approve: vec!["click".into(), "fill".into()],
            },
            ..Settings::default()
        };
        let v = serde_json::to_value(settings_view(&s)).expect("view serializes");
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(keys.contains(&"agentExec"), "wire key is agentExec: {keys:?}");
        assert!(v.get("agent_exec").is_none(), "no snake_case key on the wire");
        assert_eq!(v["agentExec"]["mode"], "whitelist");
        assert_eq!(v["agentExec"]["autoApprove"], serde_json::json!(["click", "fill"]));
        assert!(v["agentExec"].get("auto_approve").is_none());
    }

    #[test]
    fn agent_exec_round_trips_through_the_saved_shape() {
        // What the settings page sends (camelCase, like every other key).
        let sent: Settings = serde_json::from_value(serde_json::json!({
            "active": "p1",
            "agentExec": { "mode": "manual", "autoApprove": ["click", " fill"] }
        }))
        .expect("frontend payload parses");
        assert_eq!(sent.agent_exec.mode, ExecutionMode::Manual);
        assert_eq!(sent.agent_exec.auto_approve, ["click", " fill"]);

        // Saving writes it through; the disk shape is the same camelCase, so
        // the next launch reads the user's choice back.
        let mut current = Settings::default();
        merge_settings(&mut current, sent).expect("valid settings merge");
        assert_eq!(current.agent_exec.mode, ExecutionMode::Manual);
        assert_eq!(current.agent_exec.auto_approve, ["click", " fill"]);
        let on_disk = json_of(&current);
        assert_eq!(on_disk["agentExec"]["mode"], "manual");
        assert_eq!(on_disk["agentExec"]["autoApprove"], serde_json::json!(["click", " fill"]));
        let reloaded: Settings = serde_json::from_value(on_disk).expect("disk shape parses");
        assert_eq!(reloaded.agent_exec.auto_approve, ["click", " fill"]);
        assert_eq!(reloaded.agent_exec.mode, ExecutionMode::Manual);
    }

    #[test]
    fn unknown_agent_exec_mode_falls_back_to_auto() {
        let s: Settings = serde_json::from_value(serde_json::json!({
            "agentExec": { "mode": "yolo", "autoApprove": [] }
        }))
        .expect("an unknown mode must not fail the whole Settings parse");
        assert_eq!(s.agent_exec.mode, ExecutionMode::Auto);
    }

    #[test]
    fn merge_preserves_scrubbed_keys() {
        let mut current = Settings::default();
        current.providers.insert(
            "p1".into(),
            ProviderConfig { api_key: "sk-real".into(), ..provider("https://api.openai.com/v1") },
        );
        current.mcp_servers.insert(
            "m1".into(),
            McpServerConfig { name: "m".into(), url: "http://127.0.0.1/mcp".into(), api_key: "tok".into() },
        );
        let sent = Settings {
            providers: [(
                "p1".to_string(),
                ProviderConfig {
                    api_key: KEY_SENTINEL.into(),
                    ..provider("https://api.openai.com/v1/")
                },
            )]
            .into_iter()
            .collect(),
            mcp_servers: [(
                "m1".to_string(),
                McpServerConfig {
                    name: "m".into(),
                    url: "http://127.0.0.1/mcp".into(),
                    api_key: KEY_SENTINEL.into(),
                },
            )]
            .into_iter()
            .collect(),
            ..Settings::default()
        };
        merge_settings(&mut current, sent).expect("valid settings merge");
        assert_eq!(current.providers["p1"].api_key, "sk-real");
        assert_eq!(current.mcp_servers["m1"].api_key, "tok");
    }

    // --- base URL (#63) ---------------------------------------------------------

    #[test]
    fn base_url_is_normalized_to_the_api_root() {
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url(" https://open.bigmodel.cn/api/paas/v4/ ").unwrap(),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        // A pasted full endpoint is cut back to the root instead of being
        // doubled into `…/chat/completions/chat/completions` at request time.
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/chat/completions").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:11434/CHAT/COMPLETIONS/").unwrap(),
            "http://localhost:11434"
        );
        // A whole pasted endpoint with its query string: the suffix goes, the
        // query stays.
        assert_eq!(
            normalize_base_url(
                "https://res.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2024-06-01"
            )
            .unwrap(),
            "https://res.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-06-01"
        );
        // The suffix is cut from the path only — a query that merely mentions
        // it is left alone.
        assert_eq!(
            normalize_base_url("https://x.test/v1?next=/chat/completions/").unwrap(),
            "https://x.test/v1?next=/chat/completions/"
        );
        for bad in ["", "  ", "api.openai.com/v1", "ftp://api.openai.com/v1", "chat/completions"] {
            assert!(normalize_base_url(bad).is_err(), "{bad:?} must be rejected");
        }
        // The rejected URL may carry a key in its query — never echo it.
        let err = normalize_base_url("api.openai.com/v1?key=sk-secret").unwrap_err();
        assert!(!err.contains("sk-secret"), "{err}");
    }

    #[test]
    fn merge_normalizes_base_urls_in_place() {
        let mut current = Settings::default();
        merge_settings(
            &mut current,
            incoming(&[("p1", " https://api.openai.com/v1/chat/completions/ ")]),
        )
        .expect("valid settings merge");
        assert_eq!(current.providers["p1"].base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn rejected_save_leaves_the_mirror_untouched() {
        let mut current = Settings::default();
        merge_settings(&mut current, incoming(&[("p1", "https://api.openai.com/v1")]))
            .expect("valid settings merge");
        let before = json_of(&current);

        // p1 is a valid edit, p2 the invalid one: the valid part must not land
        // either — a save is all or nothing.
        let err = merge_settings(
            &mut current,
            incoming(&[
                ("p1", "https://open.bigmodel.cn/api/paas/v4"),
                ("p2", "api.openai.com/v1"),
            ]),
        )
        .unwrap_err();
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        // The key names the provider: every test provider's display name is
        // the same "p", so only the key tells the user which entry to fix.
        assert!(err.message.contains("p2"), "names the offending provider: {}", err.message);
        assert_eq!(json_of(&current), before, "a rejected save changes nothing");
    }

    #[test]
    fn rejected_provider_is_named_by_key_when_the_name_cannot() {
        let renamed = ProviderConfig { name: "智谱 GLM".into(), ..provider("bad") };
        assert_eq!(provider_label("glm", &renamed), "「智谱 GLM」(glm)");
        // No name at all: the key alone.
        let unnamed = ProviderConfig { name: String::new(), ..provider("bad") };
        assert_eq!(provider_label("glm", &unnamed), "「glm」");
        // A new provider is named after its key: "「glm」(glm)" would repeat it.
        let keyed = ProviderConfig { name: "glm".into(), ..provider("bad") };
        assert_eq!(provider_label("glm", &keyed), "「glm」");
    }

    #[test]
    fn the_save_path_writes_the_merged_copy_before_it_becomes_the_mirror() {
        let current = incoming(&[("p1", "https://api.openai.com/v1")]);
        let sent = incoming(&[
            ("p1", "https://api.openai.com/v1"),
            ("p2", "https://api.openai.com/v1"),
        ]);

        // Happy path: exactly the merged value is persisted and comes back.
        let mut persisted: Option<serde_json::Value> = None;
        let next = merged_settings(&current, sent.clone(), |merged| {
            persisted = Some(json_of(merged));
            Ok(())
        })
        .expect("valid settings merge");
        assert_eq!(persisted, Some(json_of(&next)));
        assert_eq!(next.providers.len(), 2);
        assert_eq!(current.providers.len(), 1, "the caller's mirror is only replaced by the result");

        // A rejected save never reaches the disk.
        let mut wrote = false;
        let err = merged_settings(&current, incoming(&[("p2", "api.openai.com/v1")]), |_| {
            wrote = true;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        assert!(!wrote, "nothing is persisted for a rejected save");

        // A failed write yields no new mirror, so the settings in use keep
        // matching what is on disk.
        let err = merged_settings(&current, sent, |_| Err("disk full".into())).unwrap_err();
        assert_eq!(err.message, "disk full");
    }

    // --- proxy (#63) ------------------------------------------------------------

    #[test]
    fn manual_proxy_needs_a_usable_host_and_port() {
        let mut manual = ProxySettings {
            mode: ProxyMode::Manual,
            host: "127.0.0.1".into(),
            port: 7890,
            ..ProxySettings::default()
        };
        assert!(validate_proxy(&manual).is_ok());
        manual.host = "[::1]".into();
        assert!(validate_proxy(&manual).is_ok());

        for (host, port) in [("127.0.0.1", 0), ("   ", 7890), ("not a host", 7890)] {
            manual.host = host.into();
            manual.port = port;
            let err = validate_proxy(&manual).unwrap_err();
            assert_eq!(err.code, AppErrorCode::InvalidInput);
        }

        // System / Off need no host or port: the form sends 0 for an empty port.
        for mode in [ProxyMode::System, ProxyMode::Off] {
            let loose = ProxySettings { mode, host: String::new(), port: 0, ..ProxySettings::default() };
            assert!(validate_proxy(&loose).is_ok());
        }
    }

    #[test]
    fn merge_rejects_an_unusable_manual_proxy() {
        let mut current = Settings::default();
        let mut sent = incoming(&[]);
        sent.proxy.mode = ProxyMode::Manual;
        sent.proxy.host = String::new();
        let err = merge_settings(&mut current, sent).unwrap_err();
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        assert_eq!(current.proxy.mode, ProxyMode::System, "nothing was written");
    }

    // --- lenient parsing of older / hand-edited configs (#63) ------------------

    #[test]
    fn sparse_providers_and_unknown_proxy_modes_still_parse() {
        let s: Settings = serde_json::from_value(serde_json::json!({
            "providers": { "p": { "format": "openai" } },
            "proxy": { "mode": "vpn", "host": "", "port": 0 }
        }))
        .expect("must not fail the whole Settings parse");
        let p = &s.providers["p"];
        assert!(p.name.is_empty() && p.base_url.is_empty() && p.api_key.is_empty() && p.model.is_empty());
        assert_eq!(s.proxy.mode, ProxyMode::System);
    }

    // --- corrupt-settings backups (#63) ----------------------------------------

    #[test]
    fn corrupt_backups_keep_the_newest_distinct_snapshots() {
        let dir = std::env::temp_dir().join(format!(
            "xbrowser-settings-backup-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // Look-alikes the prune must never touch.
        std::fs::write(dir.join("settings-corrupt-x.json"), "keep").unwrap();
        std::fs::write(dir.join("notes-settings-corrupt-1.json"), "keep").unwrap();

        for (secs, body) in [(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e"), (6, "f"), (7, "g")] {
            write_corrupt_backup(&dir, secs, body);
        }
        let names: Vec<String> = corrupt_backups(&dir)
            .into_iter()
            .map(|(_, p)| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "settings-corrupt-7.json",
                "settings-corrupt-6.json",
                "settings-corrupt-5.json",
                "settings-corrupt-4.json",
                "settings-corrupt-3.json",
            ],
            "only the newest {} distinct snapshots survive",
            CORRUPT_BACKUPS_KEEP
        );

        // The every-launch case: the same corrupt value again writes nothing.
        write_corrupt_backup(&dir, 8, "g");
        assert!(!dir.join("settings-corrupt-8.json").exists());
        assert_eq!(corrupt_backups(&dir).len(), CORRUPT_BACKUPS_KEEP);

        // A genuinely new corrupt state is saved and pushes the oldest out.
        write_corrupt_backup(&dir, 9, "h");
        assert!(dir.join("settings-corrupt-9.json").exists());
        assert_eq!(corrupt_backups(&dir).len(), CORRUPT_BACKUPS_KEEP);
        assert!(!dir.join("settings-corrupt-3.json").exists());

        // The look-alikes are still there.
        assert_eq!(std::fs::read_to_string(dir.join("settings-corrupt-x.json")).unwrap(), "keep");
        assert_eq!(
            std::fs::read_to_string(dir.join("notes-settings-corrupt-1.json")).unwrap(),
            "keep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- local MCP server settings (token strength / listen address) -----------

    fn mcp_cfg(enabled: bool, token: &str, host: &str, port: u16) -> McpServerSettings {
        McpServerSettings {
            enabled,
            host: host.into(),
            port,
            api_key: token.into(),
            ..Default::default()
        }
    }

    #[test]
    fn an_enabled_mcp_server_refuses_a_short_token() {
        // The endpoint can run arbitrary JS in tabs and inject OS-level
        // keystrokes, so a guessable token is a full browser takeover.
        let mut cfg = mcp_cfg(true, &"a".repeat(MIN_MCP_TOKEN_LEN - 1), "127.0.0.1", 16699);
        let err = normalize_mcp_server(&mut cfg).unwrap_err();
        assert!(err.contains("令牌过短"), "err: {err}");
        // Exactly the minimum passes, untouched.
        let mut cfg = mcp_cfg(true, &"a".repeat(MIN_MCP_TOKEN_LEN), "127.0.0.1", 16699);
        normalize_mcp_server(&mut cfg).expect("the minimum length is accepted");
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 16699);
    }

    #[test]
    fn a_disabled_mcp_server_needs_no_token() {
        // The default config carries no token at all; saving the settings page
        // must not fail just because the server was never enabled.
        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 16699);
        normalize_mcp_server(&mut cfg).expect("a disabled server skips the token check");
    }

    #[test]
    fn the_mcp_listen_address_and_port_are_validated() {
        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 0);
        assert!(normalize_mcp_server(&mut cfg).is_err(), "port 0 is not bindable");
        let mut cfg = mcp_cfg(false, "", "   ", 16699);
        assert!(normalize_mcp_server(&mut cfg).is_err(), "empty host");
        // A bare IPv6 literal used to be pasted into "{host}:{port}" as
        // "::1:16699" — unbindable, with a confusing error. It comes back
        // bracketed.
        let mut cfg = mcp_cfg(false, "", "::1", 16699);
        normalize_mcp_server(&mut cfg).expect("bare IPv6 is accepted");
        assert_eq!(cfg.host, "[::1]");
        let mut cfg = mcp_cfg(false, "", "[::1]", 16699);
        normalize_mcp_server(&mut cfg).expect("bracketed IPv6 is accepted");
        assert_eq!(cfg.host, "[::1]");
        let mut cfg = mcp_cfg(false, "", "local:host", 16699);
        assert!(
            normalize_mcp_server(&mut cfg).is_err(),
            "a colon that is not an IPv6 literal is not a host we can bind"
        );
    }

    #[test]
    fn exposed_skills_are_capped_and_field_limited() {
        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 16699);
        cfg.exposed_skills = (0..60)
            .map(|i| McpExposedSkill {
                id: format!(" skill-{i} "),
                name: "长".repeat(50),
                description: "描".repeat(300),
                content: "内".repeat(9000),
            })
            .collect();
        normalize_mcp_server(&mut cfg).expect("normalize");
        assert_eq!(cfg.exposed_skills.len(), 50);
        let s = &cfg.exposed_skills[0];
        assert_eq!(s.id, "skill-0");
        assert_eq!(s.name.chars().count(), 40);
        assert_eq!(s.description.chars().count(), 200);
        assert_eq!(s.content.chars().count(), 8000);

        // Empty ids are dropped (they would collide on the prompt surface).
        cfg.exposed_skills = vec![McpExposedSkill {
            id: "   ".into(),
            name: "x".into(),
            description: String::new(),
            content: "c".into(),
        }];
        normalize_mcp_server(&mut cfg).expect("normalize");
        assert!(cfg.exposed_skills.is_empty());
    }

    #[test]
    fn mcp_audit_settings_default_to_100_in_memory_and_validate_max() {
        let def = McpServerSettings::default();
        assert_eq!(def.audit_log_max_entries, 100);
        assert!(!def.audit_log_persist);

        // 0 / missing falls back to the default instead of keeping nothing.
        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 16699);
        cfg.audit_log_max_entries = 0;
        normalize_mcp_server(&mut cfg).unwrap();
        assert_eq!(cfg.audit_log_max_entries, 100);

        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 16699);
        cfg.audit_log_max_entries = 5001;
        assert!(normalize_mcp_server(&mut cfg).is_err());
        let mut cfg = mcp_cfg(false, "", "127.0.0.1", 16699);
        cfg.audit_log_max_entries = 5000;
        assert!(normalize_mcp_server(&mut cfg).is_ok());
        assert!(cfg.audit_log_max_entries == 5000);
    }

    #[test]
    fn the_bulk_settings_save_cannot_persist_a_weak_mcp_token() {
        // `merge_settings` is the settings page's save path. It used to write
        // the MCP block straight through, so a weak token (and a port 0 that
        // binds a random port) reached disk even though the dedicated command
        // rejected it.
        let mut current = Settings::default();
        let sent = Settings {
            mcp_server: mcp_cfg(true, "short", "127.0.0.1", 16699),
            ..Settings::default()
        };
        let err = merge_settings(&mut current, sent).expect_err("a weak token must not be saved");
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        // A rejected save leaves the stored MCP block as it was.
        assert_eq!(current.mcp_server.api_key, "");

        // A valid enabled config still goes through, brackets and all.
        let mut current = Settings::default();
        let sent = Settings {
            mcp_server: mcp_cfg(true, &"b".repeat(MIN_MCP_TOKEN_LEN), "::1", 16699),
            ..Settings::default()
        };
        merge_settings(&mut current, sent).expect("a valid config saves");
        assert_eq!(current.mcp_server.host, "[::1]");
        assert_eq!(current.mcp_server.api_key.len(), MIN_MCP_TOKEN_LEN);
    }
}

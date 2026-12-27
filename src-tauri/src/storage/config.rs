//! LLM provider configuration and shared JSON settings store.
//!
//! A provider speaks the OpenAI chat protocol (`/chat/completions`) — the
//! one wire format this build supports; it covers OpenAI, 智谱 GLM, DeepSeek
//! and Ollama, all of which implement the same shape. API keys / MCP tokens
//! live in `SettingsState` (real values, server-side only) and in the OS
//! keyring at rest; `settings.json` (and `.bak`) only holds `keyring:` account
//! references, never plaintext secrets.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use super::store::AppStore;
// Re-exported from `config` too so legacy `use super::config::open_store;`
// call sites keep resolving until main agent migrates them.
pub(crate) use super::store::open_store;

/// Shared store filename used by all storage modules.
pub const STORE_FILE: &str = "settings.json";

/// Serializes every store write transaction. The candidate map is built on a
/// clone of committed `AppStore` cache and swapped into `settings.json` by
/// atomic rename; only after that is `AppStore.cache` / `SettingsState`
/// replaced. `tauri-plugin-store` is no longer used: its `RunEvent::Exit`
/// hook force-saved caches with bare `fs::write` despite `disable_auto_save`.
use super::STORE_WRITE_LOCK;

/// Where `settings.json` lives (`app_data_dir()/settings.json`, matching the
/// historical `BaseDirectory::AppData` store location so existing user data,
/// bookmarks and `credential_names` are picked up in place).
pub(crate) fn store_file_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join(STORE_FILE))
}

fn bak_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE.to_string());
    path.with_file_name(format!("{name}.bak"))
}

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

fn tmp_path_for(path: &Path, seq: u64) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| STORE_FILE.to_string());
    path.with_file_name(format!("{name}.{}.{}.tmp", std::process::id(), seq))
}

/// Atomically replace `path` with `bytes`: write a unique same-directory
/// `<file>.<pid>.<seq>.tmp` with `create_new(true)`, `write_all` + `flush` +
/// `sync_all`, then replace the destination without ever deleting it first
/// (MoveFileExW MOVEFILE_REPLACE_EXISTING on Windows, POSIX rename elsewhere).
/// On any failure the temp file is removed and the old destination is intact.
pub(crate) fn atomic_replace_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for _ in 0..64 {
        let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = tmp_path_for(path, seq);
        let file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let write_res = (|| -> std::io::Result<()> {
            let mut f = file;
            f.write_all(bytes)?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = replace_file(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        #[cfg(not(windows))]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        return Ok(());
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temp filename",
    ))
}

#[cfg(windows)]
static REPLACE_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(windows)]
pub(crate) fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing_file: *const u16, new_file: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
    let src: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();

    // Serialize MoveFileExW within this process (concurrent ReplaceExisting on
    // the same target fails with sharing/access-denied on Windows), and retry
    // transient external locks (antivirus, search indexer, readers) briefly.
    let _guard = REPLACE_FILE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut last_err = std::io::Error::last_os_error();
    for attempt in 0..24u32 {
        let ok = unsafe {
            MoveFileExW(
                src.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        last_err = std::io::Error::last_os_error();
        let transient = matches!(last_err.raw_os_error(), Some(5 | 32 | 33));
        if !transient {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2 + u64::from(attempt) * 2));
    }
    Err(last_err)
}

#[cfg(not(windows))]
pub(crate) fn replace_file(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dst)
}

fn is_valid_store_object(raw: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(raw).is_ok_and(|v| v.is_object())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorePrepareOutcome {
    Healthy,
    Missing,
    RestoredFromBackup,
    QuarantinedCorrupt,
    /// Quarantine rename failed and the corrupt main file is still at `path`.
    QuarantineFailed,
}

/// Whether `.bak` bytes are a usable settings recovery source: must be a JSON
/// object and, when it carries `llm`, `llm` must parse as `Settings` with a
/// structurally valid active/provider pair. Never judge `.bak` only by
/// top-level `is_object` — a `.bak` whose `llm` is broken must not overwrite main.
pub(crate) fn is_usable_bak_store_bytes(raw: &[u8]) -> bool {
    let Ok(map) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(raw) else {
        return false;
    };
    match map.get(SETTINGS_KEY) {
        None => true,
        Some(llm) => match parse_llm_settings(llm) {
            Ok(s) => s.active.as_ref().is_none_or(|a| s.providers.contains_key(a)),
            Err(_) => false,
        },
    }
}

/// Startup preparation BEFORE `AppStore` loads `settings.json`.
///
/// A truncated / unparseable main file must not boot the app with empty
/// settings (which would lose `credential_names` and orphan every keyring
/// password on the first save). If `settings.json.bak` is usable
/// (`is_usable_bak_store_bytes`), losslessly quarantine the corrupt main file
/// by rename (bounded retry on transient Windows locks) and restore `.bak`
/// into place atomically WITHOUT touching `.bak`; only when `.bak` is unusable
/// do we quarantine the corrupt main file and start from defaults. A *missing*
/// main file is not restored from `.bak` (deleting `settings.json` resets).
/// If quarantine rename fails and main is still there, report `QuarantineFailed`
/// and leave BOTH main and `.bak` untouched.
pub(crate) fn prepare_store_path(path: &Path) -> StorePrepareOutcome {
    if !path.exists() {
        return StorePrepareOutcome::Missing;
    }
    if let Ok(raw) = std::fs::read(path) {
        if is_valid_store_object(&raw) {
            return StorePrepareOutcome::Healthy;
        }
    } else {
        // Exists but unreadable right now (lock/AV): leave untouched, store
        // open marks load_failed and retries; never move unreadable bytes blindly.
        return StorePrepareOutcome::Healthy;
    }

    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let bak = bak_path_for(path);
    if let Ok(bak_bytes) = std::fs::read(&bak) {
        if is_usable_bak_store_bytes(&bak_bytes) {
            match move_corrupt_main_aside(path) {
                Ok(Some(backup)) => {
                    log::error!(
                        "settings.json 无法解析，已另存为 {} 并从 .bak 恢复",
                        backup.display()
                    );
                }
                Ok(None) => return StorePrepareOutcome::Missing,
                Err(e) => {
                    log::error!("settings.json 另存失败: {e}，保留原文件与 .bak 不恢复");
                    return StorePrepareOutcome::QuarantineFailed;
                }
            }
            match atomic_replace_bytes(path, &bak_bytes) {
                Ok(()) => {
                    prune_corrupt_backups(dir);
                    return StorePrepareOutcome::RestoredFromBackup;
                }
                Err(e) => {
                    log::error!(".bak 恢复写入失败: {e}（原主文件已无损隔离）");
                    return StorePrepareOutcome::QuarantinedCorrupt;
                }
            }
        }
    }

    match move_corrupt_main_aside(path) {
        Ok(Some(backup)) => {
            log::error!(
                "settings.json 无法解析（可能被截断），已另存为 {}；本次以默认配置启动",
                backup.display()
            );
        }
        Ok(None) => return StorePrepareOutcome::Missing,
        Err(e) => {
            log::error!("settings.json 无法解析，且另存失败: {e}；保留原文件");
            return StorePrepareOutcome::QuarantineFailed;
        }
    }
    prune_corrupt_backups(dir);
    StorePrepareOutcome::QuarantinedCorrupt
}

fn move_corrupt_main_aside(path: &Path) -> Result<Option<PathBuf>, std::io::Error> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut candidate_secs = secs;
    let backup = loop {
        let candidate = dir.join(format!(
            "{CORRUPT_BACKUP_PREFIX}{candidate_secs}{CORRUPT_BACKUP_SUFFIX}"
        ));
        if !candidate.exists() {
            break candidate;
        }
        candidate_secs += 1;
    };
    // Bounded retry for transient Windows sharing/access-denied locks (AV,
    // indexer, concurrent reader): 5 attempts, 20ms apart (<=80ms total sleep).
    'quarantine: {
        for attempt in 0..5u32 {
            match std::fs::rename(path, &backup) {
                Ok(()) if backup.exists() => break 'quarantine Ok(Some(backup)),
                Ok(()) => {
                    break 'quarantine Err(std::io::Error::other(
                        "quarantine rename succeeded but backup file is missing",
                    ));
                }
                Err(e) => {
                    let original_gone = e.kind() == ErrorKind::NotFound
                        && std::fs::symlink_metadata(path).is_err();
                    if original_gone {
                        break 'quarantine Ok(None);
                    }
                    if attempt < 4 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    } else {
                        // Never report quarantine success on failed rename: the
                        // original file is still at `path` (or unverifiable).
                        break 'quarantine Err(e);
                    }
                }
            }
        }
        Err(std::io::Error::other("quarantine rename attempts exhausted"))
    }
}

fn prune_corrupt_backups(dir: &Path) {
    for (_, old) in corrupt_backups(dir).into_iter().skip(CORRUPT_BACKUPS_KEEP) {
        let _ = std::fs::remove_file(old);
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
    /// API key (kept server-side). Legacy snake_case `api_key` is accepted so
    /// every field the secret scrubber rewrites also deserializes.
    #[serde(default, alias = "api_key")]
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
    #[serde(default, alias = "api_key")]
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
    #[serde(default, alias = "api_key")]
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

/// Proxy mode for browser tabs (WebView2) AND backend HTTP clients
/// (LLM / curl / download / external MCP client).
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

/// Proxy configuration. Backend HTTP clients apply changes immediately
/// (loopback always bypasses proxy); WebView2 tab proxy is fixed at webview
/// creation time, so tab changes apply to *newly created* tabs.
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
    #[serde(default, alias = "mcp_servers")]
    pub mcp_servers: std::collections::BTreeMap<String, McpServerConfig>,
    /// Local MCP server settings (this browser as an MCP server).
    #[serde(default, alias = "mcp_server")]
    pub mcp_server: McpServerSettings,
    /// Proxy configuration for browser tabs and backend HTTP clients.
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

/// Shared in-memory mirror of settings, kept in sync with committed disk
/// state. ALWAYS holds the real plaintext secrets (resolved from the OS
/// keyring on load) so LLM clients, MCP client auth and `auth_middleware`
/// keep reading `SettingsState` unchanged; disk serialization goes through
/// [`settings_to_disk`] which replaces secrets with keyring references.
pub struct SettingsState(
    pub parking_lot::Mutex<Settings>,
    /// Unread secret references: base account (`provider:<id>`) → the EXACT
    /// vault account string on disk after `keyring:` (legacy unversioned or
    /// content-addressed versioned). Preserving the full string means a later
    /// save never rewrites a versioned unread ref back to the bare base name.
    parking_lot::Mutex<std::collections::BTreeMap<String, String>>,
);

impl Default for SettingsState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsState {
    pub fn new() -> Self {
        Self(
            parking_lot::Mutex::new(Settings::default()),
            parking_lot::Mutex::new(std::collections::BTreeMap::new()),
        )
    }

    /// Accounts (base names) whose `keyring:` reference the vault could not
    /// READ this launch. Their in-memory value is `""`, but the disk form keeps
    /// the saved reference until the user explicitly clears/replaces it.
    fn unread_secret_accounts(&self) -> std::collections::BTreeSet<String> {
        self.1.lock().keys().cloned().collect()
    }

    fn unread_secret_refs(&self) -> std::collections::BTreeMap<String, String> {
        self.1.lock().clone()
    }

    fn set_unread_secret_refs(&self, refs: std::collections::BTreeMap<String, String>) {
        *self.1.lock() = refs;
    }
}

// --- L15: OS keyring secret store -------------------------------------------

/// Prefix marking a `keyring:` reference on disk. Everything after the prefix
/// is the OS-keyring account name.
pub(crate) const KEYRING_REF_PREFIX: &str = "keyring:";
const MCP_LOCAL_SECRET_ACCOUNT: &str = "mcp-server:local";

fn provider_secret_account(id: &str) -> String {
    format!("provider:{id}")
}

fn mcp_client_secret_account(id: &str) -> String {
    format!("mcp-client:{id}")
}

/// FNV-1a 64-bit hash (deterministic across runs and platforms — never use
/// `DefaultHasher`, whose keys/algorithm are not a persistence contract).
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Content-addressed vault account for `(base_account, plaintext)`: every new
/// secret value gets its OWN vault entry, so syncing before the `settings.json`
/// commit never overwrites the value still referenced by the committed file
/// (H08). Only used for non-empty real plaintext secrets.
fn versioned_secret_account(base_account: &str, plaintext: &str) -> String {
    format!("{base_account}-{:016x}", fnv1a64(plaintext.as_bytes()))
}

/// Abstraction over the OS keyring so migration / save / clear logic can be
/// unit-tested with an in-memory mock instead of real OS credential APIs.
pub(crate) trait SecretStore: Send + Sync {
    fn get_secret(&self, account: &str) -> Result<Option<String>, String>;
    fn set_secret(&self, account: &str, value: &str) -> Result<(), String>;
    fn delete_secret(&self, account: &str) -> Result<(), String>;
}

/// Production `SecretStore` backed by Windows Credential Manager / macOS
/// Keychain / secret-service via the `keyring` crate (`credentials` helper).
pub(crate) struct KeyringSecretStore;

impl SecretStore for KeyringSecretStore {
    fn get_secret(&self, account: &str) -> Result<Option<String>, String> {
        let entry = crate::credentials::app_secret_entry(account)?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("read secret {account}: {e}")),
        }
    }

    fn set_secret(&self, account: &str, value: &str) -> Result<(), String> {
        if value.is_empty() || value == KEY_SENTINEL || value.starts_with(KEYRING_REF_PREFIX) {
            return Err("refusing to store an empty/sentinel/reference value as a secret".into());
        }
        crate::credentials::app_secret_entry(account)?
            .set_password(value)
            .map_err(|e| format!("write secret {account}: {e}"))
    }

    fn delete_secret(&self, account: &str) -> Result<(), String> {
        match crate::credentials::app_secret_entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("delete secret {account}: {e}")),
        }
    }
}

fn for_each_secret_mut(s: &mut Settings, f: &mut impl FnMut(&str, &mut String)) {
    for (id, p) in s.providers.iter_mut() {
        let account = provider_secret_account(id);
        f(&account, &mut p.api_key);
    }
    for (id, m) in s.mcp_servers.iter_mut() {
        let account = mcp_client_secret_account(id);
        f(&account, &mut m.api_key);
    }
    f(MCP_LOCAL_SECRET_ACCOUNT, &mut s.mcp_server.api_key);
}

fn for_each_secret_ref(s: &Settings, f: &mut impl FnMut(&str, &str)) {
    for (id, p) in s.providers.iter() {
        f(&provider_secret_account(id), &p.api_key);
    }
    for (id, m) in s.mcp_servers.iter() {
        f(&mcp_client_secret_account(id), &m.api_key);
    }
    f(MCP_LOCAL_SECRET_ACCOUNT, &s.mcp_server.api_key);
}

/// The `Settings` shape persisted on disk: identical fields/wire names, but
/// every non-empty secret is replaced by its stable `keyring:<account>` ref
/// (and empty/sentinel values become `""`). Never use for IPC to frontend.
/// Test entry for the no-unread-secrets case; the commit path goes through
/// [`settings_to_disk_unread`] with the mirror's unread set.
#[cfg(test)]
pub(crate) fn settings_to_disk(s: &Settings) -> Settings {
    settings_to_disk_unread(s, &std::collections::BTreeMap::new())
}

/// [`settings_to_disk`] for the live mirror: `unread_refs` maps a base account
/// to the exact saved vault ref account to keep while its in-memory value is
/// empty. Non-empty plaintext becomes `keyring:<versioned_account>` (computed
/// from the plaintext BEFORE `*val` is overwritten).
fn settings_to_disk_unread(
    s: &Settings,
    unread_refs: &std::collections::BTreeMap<String, String>,
) -> Settings {
    let mut disk = s.clone();
    for_each_secret_mut(&mut disk, &mut |account, val| {
        if val.starts_with(KEYRING_REF_PREFIX) {
            // Already a reference (kept verbatim; verified on resolution).
            return;
        }
        if val.is_empty() || val == KEY_SENTINEL {
            val.clear();
            if let Some(saved_ref) = unread_refs.get(account) {
                *val = format!("{KEYRING_REF_PREFIX}{saved_ref}");
            }
        } else {
            let vacct = versioned_secret_account(account, val);
            *val = format!("{KEYRING_REF_PREFIX}{vacct}");
        }
    });
    disk
}

#[derive(Debug, Default)]
pub(crate) struct SecretMigrationReport {
    pub migrated_plaintext: usize,
    pub resolved_refs: usize,
    pub had_refs: bool,
    pub failed_accounts: Vec<String>,
    /// Accounts whose `keyring:` reference the vault could not READ (`Err`, as
    /// opposed to "no entry"): the saved key still exists, so its reference
    /// must stay on disk until a launch can read it again.
    pub unread_accounts: Vec<String>,
    /// Base account → exact vault ref account string (without `keyring:`) for
    /// every entry of `unread_accounts`.
    pub unread_refs: std::collections::BTreeMap<String, String>,
}

/// Startup secret pass over a `Settings` deserialized from disk:
/// - `keyring:...` references are resolved from `secrets` into real values
///   for memory (`SettingsState`); a dangling reference becomes `""` so a
///   reference string is never sent as a bearer token. A reference the vault
///   failed to READ also becomes `""` in memory, but is reported in
///   `unread_accounts` so nothing overwrites it on disk this session.
/// - Legacy plaintext values (non-empty, not ref, not sentinel) are migrated
///   into `secrets` under their stable account. Real values stay in memory
///   either way. Only when every secret round-trips is the file rewritten
///   with pure references; on failure `failed_accounts` / `unread_accounts`
///   is non-empty, the old file is left untouched (user config not lost), and
///   next launch retries.
pub(crate) fn resolve_and_migrate_secrets(
    mut s: Settings,
    secrets: &dyn SecretStore,
) -> (Settings, SecretMigrationReport) {
    let mut report = SecretMigrationReport::default();
    for_each_secret_mut(&mut s, &mut |account, val| {
        if val.starts_with(KEYRING_REF_PREFIX) {
            report.had_refs = true;
            let ref_account = val[KEYRING_REF_PREFIX.len()..].trim();
            let lookup = if ref_account.is_empty() {
                account
            } else {
                ref_account
            };
            match secrets.get_secret(lookup) {
                Ok(Some(real)) => {
                    *val = real;
                    report.resolved_refs += 1;
                }
                Ok(None) => {
                    log::warn!(
                        "keyring reference for {lookup} has no entry; treating key as unset"
                    );
                    val.clear();
                }
                Err(e) => {
                    log::error!("failed to resolve keyring secret {lookup}: {e}");
                    report.unread_accounts.push(account.to_string());
                    report
                        .unread_refs
                        .insert(account.to_string(), lookup.to_string());
                    val.clear();
                }
            }
        } else if val == KEY_SENTINEL {
            // A scrub sentinel on disk is never a usable key.
            val.clear();
        } else if !val.is_empty() {
            match secrets.set_secret(account, val) {
                Ok(()) => report.migrated_plaintext += 1,
                Err(e) => {
                    log::error!("migrating secret {account} to OS keyring failed: {e}");
                    report.failed_accounts.push(account.to_string());
                }
            }
        }
    });
    (s, report)
}

/// Ensure every non-empty plaintext secret in `s` is present in `secrets` at
/// its CONTENT-ADDRESSED versioned account BEFORE any disk write. Old versioned
/// accounts are NEVER overwritten here, so a later failure on another provider
/// or on `settings.json` cannot change what the committed file resolves to
/// (H08). Never writes `KEY_SENTINEL` or a `keyring:` reference into the vault.
fn sync_secrets_to_keyring(
    s: &Settings,
    secrets: &dyn SecretStore,
    tolerate_failures: bool,
) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for_each_secret_ref(s, &mut |account, val| {
        if val.is_empty() {
            return;
        }
        if val == KEY_SENTINEL || val.starts_with(KEYRING_REF_PREFIX) {
            first_err
                .get_or_insert_with(|| "密钥占位符或引用未回填为真实密钥，已拒绝保存".to_string());
            return;
        }
        let vacct = versioned_secret_account(account, val);
        if matches!(secrets.get_secret(&vacct), Ok(Some(existing)) if existing == val) {
            return;
        }
        if let Err(e) = secrets.set_secret(&vacct, val) {
            if tolerate_failures {
                log::error!("写入版本化 keyring 条目失败 ({vacct}): {e}");
            } else {
                log::error!("saving secret to OS keyring failed ({vacct}): {e}");
                first_err.get_or_insert_with(|| {
                    "无法将密钥保存到系统钥匙串，设置未写入磁盘，请重试".to_string()
                });
            }
        }
    });
    match first_err {
        Some(msg) => Err(msg),
        None => Ok(()),
    }
}

/// Collect every `keyring:` ref account referenced anywhere inside a stored
/// `llm` JSON value (both via `Settings` + `for_each_secret_ref` and a raw
/// string walk so partial / snake_case shapes are covered too).
fn collect_refs_from_llm_json(v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
    fn walk(v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
        match v {
            serde_json::Value::String(s) => {
                if let Some(r) = s
                    .strip_prefix(KEYRING_REF_PREFIX)
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                {
                    out.insert(r.to_string());
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr {
                    walk(item, out);
                }
            }
            serde_json::Value::Object(map) => {
                for val in map.values() {
                    walk(val, out);
                }
            }
            _ => {}
        }
    }
    if let Ok(s) = serde_json::from_value::<Settings>(v.clone()) {
        for_each_secret_ref(&s, &mut |_account, val| {
            if let Some(ref_acct) = val
                .strip_prefix(KEYRING_REF_PREFIX)
                .filter(|r| !r.is_empty())
            {
                out.insert(ref_acct.to_string());
            }
        });
    }
    walk(v, out);
}

fn collect_bak_secret_refs(bak_file: &Path) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Ok(raw) = std::fs::read(bak_file) {
        if let Ok(map) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&raw)
        {
            for key in [SETTINGS_KEY, "settings"] {
                if let Some(llm) = map.get(key) {
                    collect_refs_from_llm_json(llm, &mut out);
                }
            }
        }
    }
    out
}

/// Best-effort deletion of vault entries no longer referenced after a commit.
/// `next_disk` is the exact disk form just committed, and `.bak` on disk was
/// just refreshed to the previous main file: every `keyring:<ref>` account in
/// EITHER is LIVE and protected (R-001: recovering from `.bak` must still find
/// every referenced vault entry). Candidates are the previous versioned/base
/// accounts, saved unread refs, explicit-clear base accounts, and accounts
/// referenced by the pre-commit main / `.bak` — deleted only when absent from
/// the protected set. Runs ONLY after disk commit succeeds.
#[allow(clippy::too_many_arguments)]
fn cleanup_removed_secrets(
    current: &Settings,
    next_disk: &Settings,
    prev_unread_refs: &std::collections::BTreeMap<String, String>,
    force_delete_bases: &std::collections::BTreeSet<String>,
    prev_main_llm: Option<&serde_json::Value>,
    prev_bak_refs: &std::collections::BTreeSet<String>,
    store_path: &Path,
    secrets: &dyn SecretStore,
    extra_protect_refs: &std::collections::BTreeSet<String>,
) {
    let mut next_refs = std::collections::BTreeSet::new();
    for_each_secret_ref(next_disk, &mut |account, val| {
        if let Some(ref_acct) = val
            .strip_prefix(KEYRING_REF_PREFIX)
            .filter(|r| !r.is_empty())
        {
            next_refs.insert(ref_acct.to_string());
        } else if !val.starts_with(KEYRING_REF_PREFIX) && !val.is_empty() && val != KEY_SENTINEL {
            next_refs.insert(versioned_secret_account(account, val));
        }
    });
    next_refs.extend(extra_protect_refs.iter().cloned());
    // Protect refs still referenced by the backup written for this commit
    // (or a pre-existing `.bak` if refreshing `.bak` failed).
    next_refs.extend(collect_bak_secret_refs(&bak_path_for(store_path)));

    let mut candidates = std::collections::BTreeSet::new();
    for_each_secret_ref(current, &mut |account, val| {
        // Legacy unversioned account (also covers orphan bases of cleared keys).
        candidates.insert(account.to_string());
        if let Some(ref_acct) = val
            .strip_prefix(KEYRING_REF_PREFIX)
            .filter(|r| !r.is_empty())
        {
            candidates.insert(ref_acct.to_string());
        } else if !val.starts_with(KEYRING_REF_PREFIX) && !val.is_empty() && val != KEY_SENTINEL {
            candidates.insert(versioned_secret_account(account, val));
        }
    });
    if let Some(prev_llm) = prev_main_llm {
        collect_refs_from_llm_json(prev_llm, &mut candidates);
    }
    candidates.extend(prev_bak_refs.iter().cloned());
    for (base, saved_ref) in prev_unread_refs {
        candidates.insert(base.clone());
        if !saved_ref.is_empty() {
            candidates.insert(saved_ref.clone());
        }
    }
    for base in force_delete_bases {
        candidates.insert(base.clone());
        if let Some(saved_ref) = prev_unread_refs.get(base).filter(|r| !r.is_empty()) {
            candidates.insert(saved_ref.clone());
        }
    }

    for cand in candidates {
        if next_refs.contains(&cand) {
            continue;
        }
        if let Err(e) = secrets.delete_secret(&cand) {
            log::warn!("cleaning removed keyring entry {cand} failed: {e}");
        }
    }
}

fn fold_secret_key_alias(obj: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(snake) = obj.remove("api_key") {
        let use_snake = match obj.get("apiKey") {
            None => true,
            Some(serde_json::Value::String(s))
                if s.is_empty() && snake.as_str().is_some_and(|n| !n.is_empty()) =>
            {
                true
            }
            _ => false,
        };
        if use_snake {
            obj.insert("apiKey".to_string(), snake);
        }
    }
}

/// Parse an `llm` JSON object into `Settings`, folding every snake_case alias
/// the secret scrubber visits (`api_key`, `mcp_servers`, `mcp_server`) into its
/// camelCase field BEFORE serde runs so `scrub` output is 100% deserializable
/// (and dual `apiKey` + `api_key` keys never trip serde's duplicate-field check).
/// Once migrated and committed, serialization emits canonical camelCase only.
pub(crate) fn parse_llm_settings(v: &serde_json::Value) -> Result<Settings, String> {
    let mut norm = v.clone();
    if let Some(root) = norm.as_object_mut() {
        if let Some(snake) = root.remove("mcp_servers") {
            if let Some(camel) = root.get_mut("mcpServers") {
                if let (Some(cm), Some(sm)) = (camel.as_object_mut(), snake.as_object()) {
                    for (k, val) in sm {
                        cm.entry(k.clone()).or_insert_with(|| val.clone());
                    }
                } else if camel.is_null() {
                    *camel = snake;
                }
            } else {
                root.insert("mcpServers".to_string(), snake);
            }
        }
        if let Some(snake) = root.remove("mcp_server") {
            if let Some(camel) = root.get_mut("mcpServer") {
                if let (Some(cm), Some(sm)) = (camel.as_object_mut(), snake.as_object()) {
                    for (k, val) in sm {
                        cm.entry(k.clone()).or_insert_with(|| val.clone());
                    }
                } else if camel.is_null() {
                    *camel = snake;
                }
            } else {
                root.insert("mcpServer".to_string(), snake);
            }
        }
        if let Some(providers) = root.get_mut("providers").and_then(|p| p.as_object_mut()) {
            for p in providers.values_mut() {
                if let Some(pm) = p.as_object_mut() {
                    fold_secret_key_alias(pm);
                }
            }
        }
        if let Some(servers) = root.get_mut("mcpServers").and_then(|m| m.as_object_mut()) {
            for m in servers.values_mut() {
                if let Some(mm) = m.as_object_mut() {
                    fold_secret_key_alias(mm);
                }
            }
        }
        if let Some(local) = root.get_mut("mcpServer").and_then(|m| m.as_object_mut()) {
            fold_secret_key_alias(local);
        }
    }
    serde_json::from_value::<Settings>(norm).map_err(|e| e.to_string())
}

/// Write `plaintext` into its content-addressed versioned vault account (unless
/// already present with identical value) and VERIFY `get_secret` returns that
/// exact plaintext. Returns the verified vault account name, or `None` when the
/// vault write/read failed — callers must NEVER write a `keyring:` ref on `None`.
fn ensure_plaintext_in_vault_verified(
    account: &str,
    plaintext: &str,
    secrets: &dyn SecretStore,
) -> Option<String> {
    if plaintext.is_empty() || plaintext == KEY_SENTINEL || plaintext.starts_with(KEYRING_REF_PREFIX) {
        return None;
    }
    let vacct = versioned_secret_account(account, plaintext);
    let already_ok =
        matches!(secrets.get_secret(&vacct), Ok(Some(existing)) if existing == plaintext);
    if !already_ok {
        if let Err(e) = secrets.set_secret(&vacct, plaintext) {
            log::error!("密钥写入钥匙串失败 ({vacct}): {e}");
            return None;
        }
    }
    match secrets.get_secret(&vacct) {
        Ok(Some(existing)) if existing == plaintext => Some(vacct),
        Ok(_) => {
            log::error!("密钥写入钥匙串后校验未通过 ({vacct})");
            None
        }
        Err(e) => {
            log::error!("密钥写入钥匙串后读取校验失败 ({vacct}): {e}");
            None
        }
    }
}

/// Visit every secret field in an `llm` JSON object (`apiKey` and legacy /
/// hand-written `api_key`, plus snake_case `mcp_servers` / `mcp_server`
/// containers) with its keyring base account (R-029).
fn for_each_llm_secret_field_mut(
    llm: &mut serde_json::Value,
    mut f: impl FnMut(&mut serde_json::Value, &str),
) {
    if let Some(providers) = llm.get_mut("providers").and_then(|v| v.as_object_mut()) {
        for (id, p) in providers.iter_mut() {
            let account = provider_secret_account(id);
            for key in ["apiKey", "api_key"] {
                if let Some(ak) = p.get_mut(key) {
                    f(ak, &account);
                }
            }
        }
    }
    for container in ["mcpServers", "mcp_servers"] {
        if let Some(servers) = llm.get_mut(container).and_then(|v| v.as_object_mut()) {
            for (id, m) in servers.iter_mut() {
                let account = mcp_client_secret_account(id);
                for key in ["apiKey", "api_key"] {
                    if let Some(ak) = m.get_mut(key) {
                        f(ak, &account);
                    }
                }
            }
        }
    }
    for container in ["mcpServer", "mcp_server"] {
        if let Some(m) = llm.get_mut(container) {
            for key in ["apiKey", "api_key"] {
                if let Some(ak) = m.get_mut(key) {
                    f(ak, MCP_LOCAL_SECRET_ACCOUNT);
                }
            }
        }
    }
}

/// Structural redaction for a `llm` JSON object: any non-empty `apiKey` /
/// `api_key` that is not already a `keyring:` ref is replaced by its canonical
/// versioned keyring ref (and sentinel values by `""`), so neither
/// `settings.json`, `.bak` nor the cache ever carries a plaintext secret.
/// Callers only run this on maps whose secrets are already in the vault (or
/// hold secret scrubbing off otherwise). Reference strings contain no secret.
fn scrub_llm_value_refs(llm: &mut serde_json::Value) {
    for_each_llm_secret_field_mut(llm, |v, account| {
        let replace = match v.as_str() {
            Some(s) if s.is_empty() || s.starts_with(KEYRING_REF_PREFIX) => None,
            Some(s) if s == KEY_SENTINEL => Some(String::new()),
            // Versioned content-addressed account: the migration commits the
            // vault entry under this account and cleanup deletes the legacy
            // base account. Writing the unversioned base ref into `.bak`
            // produced backups that resolved to nothing after recovery.
            Some(s) => Some(format!(
                "{KEYRING_REF_PREFIX}{}",
                versioned_secret_account(account, s)
            )),
            None => None,
        };
        if let Some(rep) = replace {
            *v = serde_json::Value::String(rep);
        }
    });
}

/// Vault-backed variant of `scrub_llm_value_refs` for historical `.bak`
/// scrubbing (R-001): a plaintext value is written to its versioned vault
/// account (and verified present) BEFORE being replaced by its `keyring:`
/// reference. If the vault write/read fails, that field keeps its plaintext in
/// `.bak` so `.bak` never points at a non-existent vault entry.
fn scrub_llm_value_refs_with_vault(llm: &mut serde_json::Value, secrets: &dyn SecretStore) {
    for_each_llm_secret_field_mut(llm, |v, account| {
        let Some(s) = v.as_str() else {
            return;
        };
        if s.is_empty() || s.starts_with(KEYRING_REF_PREFIX) {
            return;
        }
        if s == KEY_SENTINEL {
            *v = serde_json::Value::String(String::new());
            return;
        }
        if let Some(vacct) = ensure_plaintext_in_vault_verified(account, s, secrets) {
            *v = serde_json::Value::String(format!("{KEYRING_REF_PREFIX}{vacct}"));
        } else {
            log::error!("备份中的密钥未能入库并验证；保留原值，不写入空串或悬空引用");
        }
    });
}

/// Text-level redaction of `"apiKey"` / `"api_key"` string values. Kept for
/// non-destructive tests / inspection only: NEVER use on the only surviving
/// copy of user data (quarantine snapshots or `backup_corrupt_value`), where
/// blanking `""` destroys the sole copy of an un-vaulted key.
#[cfg(test)]
fn redact_secret_fields_in_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            let ch_len = utf8_char_len(bytes[i]);
            let end = (i + ch_len).min(text.len());
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }
        // Find the end of this JSON string token (handling escapes).
        let mut j = i + 1;
        let mut closed = false;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                let next = j + 1;
                j = if next < bytes.len() {
                    (next + utf8_char_len(bytes[next])).min(bytes.len())
                } else {
                    next
                };
                continue;
            }
            if bytes[j] == b'"' {
                closed = true;
                break;
            }
            j += 1;
        }
        let token = &text[i..j.min(text.len())]; // includes opening quote
        let after_token = if closed { j + 1 } else { j.min(text.len()) };
        // `token` above is [opening quote .. before closing quote), so compare
        // the inner key text (or explicitly include the closing quote).
        let inner_key = if closed { &text[i + 1..j] } else { "" };
        let is_secret_key = closed && (inner_key == "apiKey" || inner_key == "api_key");
        let mut k = after_token;
        while k < bytes.len() && (bytes[k] as char).is_ascii_whitespace() {
            k += 1;
        }
        if is_secret_key && k < bytes.len() && bytes[k] == b':' {
            out.push_str(token);
            out.push('"');
            // Copy whitespace + colon + whitespace verbatim.
            let colon_end = k + 1;
            let mut vpos = colon_end;
            while vpos < bytes.len() && (bytes[vpos] as char).is_ascii_whitespace() {
                vpos += 1;
            }
            out.push_str(&text[after_token..vpos]);
            if vpos < bytes.len() && bytes[vpos] == b'"' {
                // Parse the value string token.
                let mut m = vpos + 1;
                let mut vclosed = false;
                while m < bytes.len() {
                    if bytes[m] == b'\\' {
                        let next = m + 1;
                        m = if next < bytes.len() {
                            (next + utf8_char_len(bytes[next])).min(bytes.len())
                        } else {
                            next
                        };
                        continue;
                    }
                    if bytes[m] == b'"' {
                        vclosed = true;
                        break;
                    }
                    m += 1;
                }
                let inner = &text[vpos + 1..m.min(text.len())];
                let keep = inner.is_empty()
                    || inner.starts_with(KEYRING_REF_PREFIX)
                    || inner == KEY_SENTINEL;
                if keep && vclosed {
                    // Include BOTH quotes [vpos..m+1]; earlier code sliced off
                    // the closing quote while advancing past it.
                    out.push_str(&text[vpos..m + 1]);
                } else {
                    // Plaintext secret (or an unterminated string literal):
                    // replace with a closed empty string, never leave bytes.
                    out.push_str("\"\"");
                }
                i = if vclosed { m + 1 } else { m.min(text.len()) };
                continue;
            }
            // Non-string value (null/number/etc.) — leave as-is and continue.
            i = vpos;
            continue;
        }
        out.push_str(token);
        if closed {
            out.push('"');
        }
        i = after_token;
    }
    out
}

#[cfg(test)]
fn utf8_char_len(first_byte: u8) -> usize {
    if first_byte < 0x80 {
        1
    } else if first_byte & 0xE0 == 0xC0 {
        2
    } else if first_byte & 0xF0 == 0xE0 {
        3
    } else if first_byte & 0xF8 == 0xF0 {
        4
    } else {
        1
    }
}

/// After a successful keyring migration, scrub a parseable pre-existing `.bak`
/// IN PLACE (atomic rewrite) so historical plaintext API keys don't linger in
/// the live recovery backup. `.bak` keeps keyring references so recovery still
/// resolves keys from the OS vault: any historical plaintext in `.bak` is
/// written into its versioned vault account AND read-verified BEFORE the `.bak`
/// is replaced with refs (and kept verbatim if the vault refuses it) (R-001).
///
/// NEVER touch `settings-corrupt-*.json` quarantine files here: they are the
/// lossless, immutable byte-for-byte isolation of a corrupt main file and may
/// hold the ONLY surviving copy of a key (`sk-only-copy`). Never blank them to
/// `""` and never rewrite them in place. Unparseable `.bak` text is likewise
/// left untouched rather than blanking unknown keys.
fn sanitize_secret_backups_on_disk(dir: &Path, secrets: &dyn SecretStore) -> usize {
    let mut rewritten = 0;
    let bak = dir.join(format!("{STORE_FILE}.bak"));
    if let Ok(raw) = std::fs::read_to_string(&bak) {
        if let Ok(mut map) = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
        {
            let before = serde_json::to_value(&map).ok();
            for key in [SETTINGS_KEY, "settings"] {
                if let Some(llm) = map.get_mut(key) {
                    scrub_llm_value_refs_with_vault(llm, secrets);
                }
            }
            let after = serde_json::to_value(&map).ok();
            // Only rewrite when scrubbing actually changed the parsed map,
            // avoiding gratuitous .bak mtime churn on pretty-print differences.
            if before != after {
                if let Ok(redacted) = serde_json::to_string_pretty(&map) {
                    if atomic_replace_bytes(&bak, redacted.as_bytes()).is_ok() {
                        rewritten += 1;
                    }
                }
            }
        }
    }
    rewritten
}

// --- Unified atomic store transactions (M43 / M44) --------------------------

fn scrub_store_map_secret_keys(map: &mut serde_json::Map<String, serde_json::Value>) {
    // Real settings key is `SETTINGS_KEY` ("llm"); also scrub a hypothetical
    // `"settings"` key defensively in case any caller stores one.
    for key in [SETTINGS_KEY, "settings"] {
        if let Some(llm) = map.get_mut(key) {
            scrub_llm_value_refs(llm);
        }
    }
}

pub(crate) fn clean_store_map_for_disk(
    map: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut clean = map.clone();
    scrub_store_map_secret_keys(&mut clean);
    clean
}

/// Whether the store map's `llm` section still holds any user-supplied
/// plaintext secret (not empty / sentinel / `keyring:` ref). Used by `AppStore`
/// when healing an initial read failure: such keys must be migrated before any
/// unrelated transaction scrubs them into dangling references.
fn llm_json_has_plaintext_secret(llm: &serde_json::Value) -> bool {
    let mut probe = llm.clone();
    let mut found = false;
    for_each_llm_secret_field_mut(&mut probe, |v, _| {
        if v.as_str().is_some_and(|s| {
            !s.is_empty() && s != KEY_SENTINEL && !s.starts_with(KEYRING_REF_PREFIX)
        }) {
            found = true;
        }
    });
    found
}

pub(crate) fn llm_value_has_plaintext_secret(
    map: &serde_json::Map<String, serde_json::Value>,
) -> bool {
    // Walk the EXACT same field/container set that `scrub_llm_value_refs`
    // rewrites (including snake_case `api_key` / `mcp_servers` / `mcp_server`
    // legacy shapes). A narrower check let an unrelated store write scrub
    // hand-written snake_case secrets into keyring refs that were never
    // migrated to the vault, destroying the plaintext.
    for key in [SETTINGS_KEY, "settings"] {
        if let Some(llm) = map.get(key) {
            if llm_json_has_plaintext_secret(llm) {
                return true;
            }
        }
    }
    false
}

/// Extract plaintext secrets from arbitrary JSON (without requiring `Settings`
/// to deserialize — e.g. one provider has `maxRounds: -1` while another
/// provider's `apiKey` holds a sole-copy plaintext `sk-main-only`) and write
/// each into its content-addressed versioned vault account, verifying readback.
/// Returns `(verified_vaccts, all_verified)`. Never mutates `root` and never
/// logs secret values.
fn migrate_raw_json_plaintexts_to_vault(
    root: &serde_json::Value,
    secrets: &dyn SecretStore,
) -> (std::collections::BTreeSet<String>, bool) {
    let mut protect = std::collections::BTreeSet::new();
    let mut all_verified = true;
    let mut visit = |node: &serde_json::Value| {
        let mut probe = node.clone();
        for_each_llm_secret_field_mut(&mut probe, |v, account| {
            let Some(s) = v.as_str() else {
                return;
            };
            if s.is_empty() || s == KEY_SENTINEL || s.starts_with(KEYRING_REF_PREFIX) {
                return;
            }
            match ensure_plaintext_in_vault_verified(account, s, secrets) {
                Some(vacct) => {
                    protect.insert(vacct);
                }
                None => {
                    all_verified = false;
                    log::error!(
                        "原始配置中的明文凭据未能写入并验证钥匙串 ({account})；无损隔离原件仍保留"
                    );
                }
            }
        });
    };
    visit(root);
    if let Some(llm) = root.get(SETTINGS_KEY) {
        visit(llm);
    }
    if let Some(llm) = root.get("settings") {
        visit(llm);
    }
    (protect, all_verified)
}

/// Read-only sweep of lossless `settings-corrupt-*.json` quarantine files:
/// writes any surviving plaintext secrets into verified versioned vault
/// entries WITHOUT modifying or deleting any quarantine file. Covers a
/// truncated main file quarantined by `prepare_store_path` before `AppStore`
/// existed (its plaintext is then resolvable from the vault as well as from
/// the immutable quarantine bytes).
fn migrate_quarantined_plaintexts_to_vault(
    dir: &Path,
    secrets: &dyn SecretStore,
) -> std::collections::BTreeSet<String> {
    let mut all_protect = std::collections::BTreeSet::new();
    for (_, path) in corrupt_backups(dir) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                let (p, _ok) = migrate_raw_json_plaintexts_to_vault(&v, secrets);
                all_protect.extend(p);
            }
        }
    }
    all_protect
}

/// Default `llm` JSON in disk form (pure defaults, no secrets).
pub(crate) fn default_llm_disk_json() -> serde_json::Value {
    serde_json::to_value(settings_to_disk_unread(
        &Settings::default(),
        &std::collections::BTreeMap::new(),
    ))
    .unwrap_or_else(|_| serde_json::json!({"active": null, "providers": {}}))
}

/// Atomically replace `<main>.bak` with `bytes` (never touches main).
pub(crate) fn write_store_backup_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_replace_bytes(&bak_path_for(path), bytes)
}

/// Write `new_bytes` to `path` atomically. When `rotate_backup` is true, keeps a
/// `.bak` of the previous file if it is a valid JSON object (never overwrite a
/// good `.bak` with a corrupt main file). When `rotate_backup` is false, `.bak`
/// is left completely untouched (non-`llm` writes or `from_bak` recovery).
/// With `scrub_bak` the copy's `llm` secrets are turned into `keyring:`
/// references first; it is `false` only while secret scrubbing is held. `.bak`
/// failure only logs a warning; failure of the main atomic replacement is
/// returned and leaves both the old main file and `.bak` valid.
pub(crate) fn write_store_file_with_backup(
    path: &Path,
    new_bytes: &[u8],
    scrub_bak: bool,
    rotate_backup: bool,
) -> Result<(), String> {
    if rotate_backup {
        if let Ok(old_raw) = std::fs::read(path) {
            if let Ok(mut old_map) =
                serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&old_raw)
            {
                if scrub_bak {
                    scrub_store_map_secret_keys(&mut old_map);
                }
                if let Ok(bak_bytes) = serde_json::to_vec_pretty(&old_map) {
                    if let Err(e) = write_store_backup_bytes(path, &bak_bytes) {
                        log::warn!("updating settings.json.bak failed (main write continues): {e}");
                    }
                }
            }
        }
    }
    atomic_replace_bytes(path, new_bytes).map_err(|e| format!("原子写入 settings.json 失败: {e}"))
}

/// Transaction core delegating to `AppStore::update_map` (which serializes on
/// `AppStore.io_lock`, clones committed cache into a candidate, atomically
/// writes `.bak` + main file, and only then replaces `AppStore.cache`).
/// Callers that also coordinate `SettingsState` hold `STORE_WRITE_LOCK` around
/// the wider read-modify-write; lock order is always `STORE_WRITE_LOCK` →
/// `AppStore.io_lock`.
pub(crate) fn run_store_transaction<T, F>(store: &AppStore, mutate: F) -> Result<T, String>
where
    F: FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T, String>,
{
    store.update_map(mutate)
}

/// THE single atomic transaction entry point for the shared `settings.json`
/// key-value store (`bookmarks`, `credential_names`, `procedures`,
/// `templates`, `site_knowledge`, `linkage_enabled`, `llm`, etc.).
///
/// Contract: **the caller must NOT hold `STORE_WRITE_LOCK`** — this function
/// acquires `STORE_WRITE_LOCK` internally and delegates to
/// `update_store_atomically_locked`. Put key edits inside `mutate` on the
/// candidate `Map` (`map.insert(k, v)`) instead of `store.set` before the call.
/// On failure the candidate is dropped; `AppStore.cache` and disk stay old.
pub fn update_store_atomically<T, F>(app: &AppHandle, mutate: F) -> Result<T, String>
where
    F: FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T, String>,
{
    let _guard = STORE_WRITE_LOCK.lock();
    update_store_atomically_locked(app, mutate)
}

/// Same transaction, for callers ALREADY holding `STORE_WRITE_LOCK` (e.g.
/// `credentials::save_credential_sync` around its vault+index critical
/// section). Never locks `STORE_WRITE_LOCK` again (would deadlock on
/// non-reentrant parking_lot Mutex). Closure parameter and return types are
/// identical to `update_store_atomically`.
pub(crate) fn update_store_atomically_locked<T, F>(app: &AppHandle, mutate: F) -> Result<T, String>
where
    F: FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<T, String>,
{
    let store = open_store(app).ok_or("store unavailable")?;
    ensure_settings_synced_with_store_locked(app, &store);
    run_store_transaction(&store, mutate)
}

/// Commit a settings change after all validation/normalization succeeded on
/// `next` (in-memory form holding real keys):
/// 1. Sync new/changed secrets into `secrets` (strict: any failure → `Err`
///    with ZERO disk, cache or mirror writes; `tolerate_keyring_errors` is
///    used only by compensation rollback where refs already exist in vault).
/// 2. Atomically write candidate store map with `llm` replaced by reference
///    form (`settings_to_disk`); on success `AppStore.cache` is swapped.
/// 3. Only after disk + `AppStore.cache` success: update `SettingsState`
///    mirror and delete keyring entries of removed/cleared secrets
///    (best-effort, warn on error, never blocks the commit).
///
/// Testable with `AppStore::open_at_path`, a real `SettingsState` and a
/// `MockSecretStore` — no `AppHandle` or OS keyring involved. Caller holds
/// `STORE_WRITE_LOCK` in production.
/// Test-only no-clears wrapper around the settings commit core (production
/// callers use `persist_settings_locked_with_clears` / `commit_settings_transaction_inner`).
#[cfg(test)]
pub(crate) fn commit_settings_transaction(
    current: &Settings,
    next: &Settings,
    store: &AppStore,
    mirror: &SettingsState,
    secrets: &dyn SecretStore,
    tolerate_keyring_errors: bool,
) -> Result<(), String> {
    commit_settings_transaction_inner(
        current,
        next,
        store,
        mirror,
        secrets,
        tolerate_keyring_errors,
        &std::collections::BTreeSet::new(),
        false,
        &std::collections::BTreeSet::new(),
    )
}

/// Commit variant carrying `force_delete_bases`: base secret accounts the user
/// explicitly cleared (including previously unread accounts whose memory value
/// is `""`) or removed. Those accounts do NOT keep their old unread ref on disk,
/// their vault entries are deleted AFTER commit (unless still referenced by
/// the new disk config), and their unread state is cleared from the mirror on
/// success. Accounts that received NEW plaintext in `next` also stop being
/// unread once committed.
#[allow(clippy::too_many_arguments)]
fn commit_settings_transaction_with_clears(
    current: &Settings,
    next: &Settings,
    store: &AppStore,
    mirror: &SettingsState,
    secrets: &dyn SecretStore,
    tolerate_keyring_errors: bool,
    force_delete_bases: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    commit_settings_transaction_inner(
        current,
        next,
        store,
        mirror,
        secrets,
        tolerate_keyring_errors,
        force_delete_bases,
        false,
        &std::collections::BTreeSet::new(),
    )
}

/// Core settings commit with `.bak` rotation control and extra GC protection:
/// - `preserve_backup = true` commits main WITHOUT rotating `.bak` (mandatory
///   for `from_bak` recovery so the just-quarantined corrupt main never
///   replaces the good `.bak`).
/// - `extra_protect_refs` are vault accounts (extracted from quarantined raw
///   main JSON) protected from this commit's post-GC deletion.
#[allow(clippy::too_many_arguments)]
fn commit_settings_transaction_inner(
    current: &Settings,
    next: &Settings,
    store: &AppStore,
    mirror: &SettingsState,
    secrets: &dyn SecretStore,
    tolerate_keyring_errors: bool,
    force_delete_bases: &std::collections::BTreeSet<String>,
    preserve_backup: bool,
    extra_protect_refs: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    let prev_unread_refs = mirror.unread_secret_refs();
    let mut effective_unread = prev_unread_refs.clone();
    for base in force_delete_bases {
        effective_unread.remove(base);
    }
    let mut nonempty_next_bases = std::collections::BTreeSet::new();
    for_each_secret_ref(next, &mut |account, val| {
        if !val.is_empty() && val != KEY_SENTINEL {
            nonempty_next_bases.insert(account.to_string());
        }
    });
    effective_unread.retain(|base, _| !nonempty_next_bases.contains(base));

    // Sync versioned vault entries FIRST: any failure returns Err before disk
    // or mirror/cache changes, and never overwrites old referenced accounts.
    sync_secrets_to_keyring(next, secrets, tolerate_keyring_errors)?;
    let next_disk = settings_to_disk_unread(next, &effective_unread);
    let disk_value = serde_json::to_value(&next_disk).map_err(|e| e.to_string())?;
    // Capture the pre-commit `.bak` refs and current main disk `llm` BEFORE the
    // transaction (if it rotates `.bak`), so secrets still referenced by either
    // can be considered for GC once NEITHER main nor the new `.bak` references them.
    let prev_main_llm = store.get(SETTINGS_KEY);
    let prev_bak_refs = collect_bak_secret_refs(&bak_path_for(store.path()));
    store.update_map_with_options(preserve_backup, |candidate| {
        candidate.insert(SETTINGS_KEY.to_string(), disk_value);
        Ok(())
    })?;
    *mirror.0.lock() = next.clone();
    mirror.set_unread_secret_refs(effective_unread);
    store.set_secret_retry_needed(!mirror.unread_secret_refs().is_empty());
    // Resume secret scrubbing ONLY when the committed cache's `llm` entry holds
    // no unmigrated plaintext — never unconditionally after a recovery commit.
    let committed_has_plaintext = store
        .get(SETTINGS_KEY)
        .as_ref()
        .is_some_and(llm_json_has_plaintext_secret);
    if committed_has_plaintext {
        store.hold_secret_scrub();
    } else {
        store.resume_secret_scrub();
    }
    cleanup_removed_secrets(
        current,
        &next_disk,
        &prev_unread_refs,
        force_delete_bases,
        prev_main_llm.as_ref(),
        &prev_bak_refs,
        store.path(),
        secrets,
        extra_protect_refs,
    );
    Ok(())
}

/// Production wrapper around `commit_settings_transaction`; caller holds
/// `STORE_WRITE_LOCK`.
fn persist_settings_locked(
    app: &AppHandle,
    current: &Settings,
    next: &Settings,
    secrets: &dyn SecretStore,
    tolerate_keyring_errors: bool,
) -> Result<(), String> {
    persist_settings_locked_with_clears(
        app,
        current,
        next,
        secrets,
        tolerate_keyring_errors,
        &std::collections::BTreeSet::new(),
    )
}

fn persist_settings_locked_with_clears(
    app: &AppHandle,
    current: &Settings,
    next: &Settings,
    secrets: &dyn SecretStore,
    tolerate_keyring_errors: bool,
    force_delete_bases: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let store = open_store(app).ok_or("store unavailable")?;
    // Last line of defense (R-027): never persist while the mirror is still an
    // unsynced post-failure default. Setters must ALSO sync BEFORE constructing
    // `next` from `current` (see `ensure_mirror_for_setter`).
    ensure_mirror_for_setter(app, &store)?;
    commit_settings_transaction_with_clears(
        current,
        next,
        &store,
        state.inner(),
        secrets,
        tolerate_keyring_errors,
        force_delete_bases,
    )
}

enum LoadRawDecision {
    Main(Settings),
    Bak {
        settings: Settings,
        corrupt_main: Option<(serde_json::Value, String)>,
    },
    Default {
        corrupt_main: Option<(serde_json::Value, String)>,
    },
}

/// Pure decision for `load_raw` (unit-testable without `AppHandle`):
/// - R-030: when the main `settings.json` does NOT exist on disk (user deleted
///   it to reset, or an unrecoverable file was quarantined aside), return
///   defaults and NEVER restore from `.bak`.
/// - A present main file whose `llm` key is ABSENT also returns defaults (never
///   `.bak`): this store always writes a complete map including `llm`, so a
///   missing `llm` in a valid main file (e.g. written after user deletion)
///   means reset — resurrecting `.bak` here undoes the user's reset. The
///   caller persists default `llm` to main (and resets `.bak`) at startup.
/// - Only when `llm` is PRESENT but fails `Settings` parsing (and `.bak` has a
///   structurally valid `Settings`) may `.bak` supply `llm`; `corrupt_main` is
///   reported so the caller losslessly backs it up BEFORE adopting `.bak`.
fn decide_load_raw(
    main_file_exists: bool,
    llm_raw: Option<serde_json::Value>,
    bak_llm: Option<Settings>,
) -> LoadRawDecision {
    if !main_file_exists {
        return LoadRawDecision::Default { corrupt_main: None };
    }
    match llm_raw {
        Some(v) => match parse_llm_settings(&v) {
            Ok(s) => LoadRawDecision::Main(s),
            Err(reason) => {
                if let Some(settings) = bak_llm {
                    LoadRawDecision::Bak {
                        settings,
                        corrupt_main: Some((v, reason)),
                    }
                } else {
                    LoadRawDecision::Default {
                        corrupt_main: Some((v, reason)),
                    }
                }
            }
        },
        None => LoadRawDecision::Default { corrupt_main: None },
    }
}

/// Read `Settings` (disk form: refs or legacy plaintext) from `AppStore`'s
/// `llm` entry. Falls back to a usable `settings.json.bak` ONLY when the main
/// file exists AND `llm` is present but fails `Settings` parsing (R-030).
/// Losslessly snapshots any unparseable `llm` value BEFORE returning `.bak` or
/// defaults — never blanking its secrets. Returns `(settings, from_bak)`.
pub(crate) fn load_raw(store: &AppStore) -> (Settings, bool) {
    let main_file_exists = std::fs::symlink_metadata(store.path()).is_ok();
    let llm_raw = store.get(SETTINGS_KEY);
    let need_bak = main_file_exists
        && llm_raw
            .as_ref()
            .is_some_and(|v| parse_llm_settings(v).is_err());
    let bak_llm = if need_bak {
        load_llm_from_bak_path(store.path())
    } else {
        None
    };
    let had_llm = llm_raw.is_some();
    match decide_load_raw(main_file_exists, llm_raw, bak_llm) {
        LoadRawDecision::Main(s) => (s, false),
        LoadRawDecision::Bak {
            settings,
            corrupt_main,
        } => {
            if let Some((v, reason)) = corrupt_main {
                // R-031: losslessly back up the unparseable `llm` BEFORE adopting `.bak`.
                backup_corrupt_value(store.path(), &v, &reason);
            }
            log::warn!("settings.json 的 llm 字段解析失败，已无损备份原值并从 .bak 恢复配置");
            (settings, true)
        }
        LoadRawDecision::Default { corrupt_main } => {
            if let Some((v, reason)) = corrupt_main {
                // The `llm` value failed to parse and `.bak` has no usable copy:
                // keep a lossless snapshot of the raw value before defaults.
                backup_corrupt_value(store.path(), &v, &reason);
            } else if had_llm {
                log::warn!("settings.json 的 llm 字段无效，使用默认配置");
            }
            (Settings::default(), false)
        }
    }
}

fn load_llm_from_bak_path(main_path: &Path) -> Option<Settings> {
    let raw = std::fs::read(bak_path_for(main_path)).ok()?;
    if !is_usable_bak_store_bytes(&raw) {
        return None;
    }
    let map: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&raw).ok()?;
    let llm = map.get(SETTINGS_KEY)?;
    if llm.is_null() {
        return None;
    }
    parse_llm_settings(llm).ok()
}

/// Dump an unparseable `llm` value to `settings-corrupt-<ts>.json` next to
/// `settings.json` LOSSLESSLY (atomic write, original JSON content preserved,
/// NEVER redacted/blanked). The value failed `Settings` parsing and may still
/// hold the ONLY surviving plaintext key (`sk-only-copy`); separate
/// vault-first migration is attempted by startup sync without touching this
/// lossless snapshot. Callers are warned (without logging secret values) that
/// the snapshot may contain un-migrated secrets so it is kept recoverable.
fn backup_corrupt_value(store_path: &Path, v: &serde_json::Value, reason: &str) {
    let has_plaintext = llm_json_has_plaintext_secret(v);
    log::warn!(
        "llm 字段解析失败 ({reason})；已无损隔离到 settings-corrupt 快照（明文未置空，含明文={has_plaintext}）"
    );
    if has_plaintext {
        eprintln!(
            "[settings] warning: quarantined corrupt llm snapshot may contain unmigrated plaintext secrets; kept losslessly for recovery"
        );
    }
    let Some(dir) = store_path.parent().map(Path::to_path_buf) else {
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
pub(crate) fn corrupt_backups(dir: &std::path::Path) -> Vec<(i64, std::path::PathBuf)> {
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
            entry
                .file_type()
                .ok()?
                .is_file()
                .then(|| (secs, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    found
}

/// Write one LOSSLESS snapshot (verbatim `body` — never redacted/blanked, so a
/// sole surviving key is never destroyed), skipping duplicates already in the
/// newest kept snapshots and avoiding filename collisions within the same
/// second, then drop everything past [`CORRUPT_BACKUPS_KEEP`].
fn write_corrupt_backup(dir: &std::path::Path, secs: i64, body: &str) {
    let existing = corrupt_backups(dir);
    let already_saved = existing
        .iter()
        .take(CORRUPT_BACKUPS_KEEP)
        .any(|(_, path)| std::fs::read_to_string(path).is_ok_and(|text| text == body));
    if !already_saved {
        let mut candidate_secs = secs.max(0);
        let path = loop {
            let p = dir.join(format!(
                "{CORRUPT_BACKUP_PREFIX}{candidate_secs}{CORRUPT_BACKUP_SUFFIX}"
            ));
            if !p.exists() {
                break p;
            }
            candidate_secs = candidate_secs.saturating_add(1);
        };
        if let Err(e) = atomic_replace_bytes(&path, body.as_bytes()) {
            log::error!("写入无损隔离快照失败: {e}");
        }
    }
    // Prune even on a skipped write: older builds accumulated one file per launch.
    // Never let pruning delete the snapshot we just wrote (it sorts newest when
    // secs is current wall-clock; for small synthetic secs only prune if more
    // than KEEP exist AND our write succeeded into an unused high slot).
    for (_, path) in corrupt_backups(dir).into_iter().skip(CORRUPT_BACKUPS_KEEP) {
        let _ = std::fs::remove_file(path);
    }
}

/// Initialize the in-memory mirror from disk (or `.bak`) at startup, resolve
/// `keyring:` references and migrate legacy plaintext secrets into the OS
/// keyring, then atomically rewrite `settings.json` with references only and
/// sanitize historical `.bak` plaintext (quarantine snapshots stay immutable).
pub fn init_settings(app: &AppHandle) {
    let secrets = KeyringSecretStore;
    init_settings_with_store(app, &secrets);
}

pub(crate) fn init_settings_with_store(app: &AppHandle, secrets: &dyn SecretStore) {
    let _guard = STORE_WRITE_LOCK.lock();
    let Some(store) = open_store(app) else {
        return;
    };
    let Some(state) = app.try_state::<SettingsState>() else {
        return;
    };
    let _ = sync_settings_from_store_locked(app, &state, &store, secrets);
    // A transient read failure at startup leaves the mirror stale, and a
    // transient vault read failure leaves unread refs. Keep retrying in the
    // background in BOTH cases so recovery reloads real keys without restart.
    let needs_retry = store.is_load_failed()
        || store.settings_mirror_stale()
        || store.secret_retry_needed();
    drop(_guard);
    if needs_retry {
        spawn_retry_settings_init(app);
    }
}

/// Load settings from a readable store and run the startup secret pass.
/// Returns false when the store is still unreadable (nothing changed) or the
/// secret pass failed. Caller holds `STORE_WRITE_LOCK`.
fn sync_settings_from_store_locked(
    app: &AppHandle,
    state: &SettingsState,
    store: &AppStore,
    secrets: &dyn SecretStore,
) -> bool {
    let unread_before = state.unread_secret_accounts().len();
    let (ok, was_stale) = sync_settings_mirror_from_store(store, state, secrets);
    let unread_after = state.unread_secret_accounts().len();
    if (was_stale && !store.settings_mirror_stale()) || unread_after < unread_before {
        // Recovered after a transient startup read failure or unread keyring
        // read: tell any window that saw defaults/sentinels to reload.
        let _ = app.emit("xbr://settings-changed", ());
    }
    ok
}

/// Persist a reset full main map (keeping non-`llm` keys such as bookmarks,
/// with default `llm`) and write the SAME bytes to `.bak` so an old `.bak`
/// cannot resurrect pre-reset providers/keys on a later corruption.
fn persist_default_llm_reset(store: &AppStore) {
    let default_llm = default_llm_disk_json();
    let res = store.update_map_with_options(true, |candidate| {
        candidate.insert(SETTINGS_KEY.to_string(), default_llm);
        Ok(())
    });
    match res {
        Ok(()) => {
            if let Ok(bytes) = std::fs::read(store.path()) {
                if let Err(e) = write_store_backup_bytes(store.path(), &bytes) {
                    log::warn!("reset default llm: syncing .bak failed: {e}");
                }
            }
        }
        Err(e) => log::error!("persist default llm after reset failed: {e}"),
    }
}

/// `AppHandle`-free core of `sync_settings_from_store_locked` (unit-testable
/// with `MockSecretStore`). Returns `(secret_pass_ok, was_stale)`; on the
/// unreadable-store early return `was_stale` is false and nothing is touched.
/// Unread secret refs set `secret_retry_needed` (retryable by background task
/// and `ensure_settings_synced_with_store_locked`) without blocking settings
/// writes on unrelated fields or clobbering user-entered keys on retry.
fn sync_settings_mirror_from_store(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
) -> (bool, bool) {
    let was_load_failed = store.is_load_failed();
    if was_load_failed && !store.try_heal_initial_load() {
        return (false, false);
    }
    let was_stale = store.settings_mirror_stale();

    // Targeted unread-key retry on an already-populated mirror: only fill keys
    // that are STILL EMPTY in memory (never overwrite a user-entered new key).
    if !was_stale && !was_load_failed && store.secret_retry_needed() {
        let remaining = heal_unread_secrets_in_mirror(state, secrets);
        let ok = remaining == 0;
        store.set_secret_retry_needed(!ok);
        if ok {
            store.mark_settings_mirror_synced();
        }
        return (ok, was_stale);
    }

    let main_file_missing_before = std::fs::symlink_metadata(store.path()).is_err();
    let raw_main_llm = store.get(SETTINGS_KEY);
    let llm_missing_before = raw_main_llm.is_none();

    // Before `load_raw` snapshots bad `llm` and before any `from_bak` commit
    // replaces main, extract plaintext secrets from raw JSON (paths visited by
    // `for_each_llm_secret_field_mut` — works even when one unrelated field
    // like `maxRounds: -1` breaks `Settings` parse) into verified versioned
    // vault entries. Quarantine files themselves are NEVER modified.
    let mut extra_protect = std::collections::BTreeSet::new();
    if let Some(raw_llm) = &raw_main_llm {
        let (p, all_verified) = migrate_raw_json_plaintexts_to_vault(raw_llm, secrets);
        extra_protect.extend(p);
        if !all_verified {
            store.hold_secret_scrub();
        }
    }
    if let Some(dir) = store.path().parent() {
        extra_protect.extend(migrate_quarantined_plaintexts_to_vault(dir, secrets));
    }

    let (loaded, from_bak) = load_raw(store);
    let ok =
        startup_secret_pass_with_protect(store, state, loaded, from_bak, secrets, &extra_protect);
    // The mirror now holds data read from a readable store (not a blind
    // post-failure default): allow setters to run; unread refs stay protected
    // on disk by `unread_refs` and drive background retries via
    // `secret_retry_needed`. Never mark synced unconditionally on unread.
    store.mark_settings_mirror_synced();
    store.set_secret_retry_needed(!state.unread_secret_refs().is_empty());
    if ok {
        if main_file_missing_before || llm_missing_before {
            persist_default_llm_reset(store);
        }
        if let Some(dir) = store.path().parent() {
            sanitize_secret_backups_on_disk(dir, secrets);
        }
    }
    (ok, was_stale)
}

/// Pure core used by setters and `MockSecretStore` tests: never hand back a
/// stale default mirror for a write — sync first and refuse if still stale.
fn synced_settings_for_write(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
) -> Result<Settings, String> {
    if store.settings_mirror_stale() || store.secret_retry_needed() {
        let _ = sync_settings_mirror_from_store(store, state, secrets);
    }
    if store.settings_mirror_stale() {
        return Err("settings.json 当前无法读取，已拒绝基于默认配置覆盖磁盘设置".to_string());
    }
    Ok(state.0.lock().clone())
}

/// AppHandle wrapper for setters under `STORE_WRITE_LOCK` (R-027): runs the
/// canonical `ensure_settings_synced_with_store_locked` and fails closed when
/// the mirror is still unsynced so callers never clone a default `current`.
fn ensure_mirror_for_setter(app: &AppHandle, store: &AppStore) -> Result<(), String> {
    ensure_settings_synced_with_store_locked(app, store);
    if store.settings_mirror_stale() {
        return Err("settings.json 当前无法读取，已拒绝基于默认配置覆盖磁盘设置".to_string());
    }
    Ok(())
}

/// Called under `STORE_WRITE_LOCK` before any settings read/write: if the
/// startup read failed but the file is readable again (or a prior write healed
/// the cache), or unread secret refs still need re-reading, sync BEFORE using
/// the mirror.
pub(crate) fn ensure_settings_synced_with_store_locked(app: &AppHandle, store: &AppStore) {
    if !store.settings_mirror_stale() && !store.secret_retry_needed() {
        return;
    }
    let Some(state) = app.try_state::<SettingsState>() else {
        return;
    };
    let _ = sync_settings_from_store_locked(app, &state, store, &KeyringSecretStore);
}

fn spawn_retry_settings_init(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        for _ in 0..240u32 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let done = {
                let _guard = STORE_WRITE_LOCK.lock();
                let Some(store) = open_store(&app) else {
                    break;
                };
                let needs_retry = store.is_load_failed()
                    || store.settings_mirror_stale()
                    || store.secret_retry_needed();
                if !needs_retry {
                    break;
                }
                if let Some(state) = app.try_state::<SettingsState>() {
                    let _ =
                        sync_settings_from_store_locked(&app, &state, &store, &KeyringSecretStore);
                }
                !(store.is_load_failed()
                    || store.settings_mirror_stale()
                    || store.secret_retry_needed())
            };
            if done {
                break;
            }
        }
    });
}

fn secret_field_mut_by_base<'a>(s: &'a mut Settings, base: &str) -> Option<&'a mut String> {
    if base == MCP_LOCAL_SECRET_ACCOUNT {
        return Some(&mut s.mcp_server.api_key);
    }
    if let Some(id) = base.strip_prefix("provider:") {
        if let Some(p) = s.providers.get_mut(id) {
            return Some(&mut p.api_key);
        }
    }
    if let Some(id) = base.strip_prefix("mcp-client:") {
        if let Some(m) = s.mcp_servers.get_mut(id) {
            return Some(&mut m.api_key);
        }
    }
    None
}

/// Re-read unread vault refs from `secrets` and fill ONLY in-memory secret
/// fields that are still `""` — a non-empty key already entered/saved by the
/// user is NEVER overwritten. Removes healed entries from `unread_refs` and
/// returns how many unread accounts remain unreadable (`Err`).
///
/// Locking: no vault I/O is done while holding any `SettingsState` mutex; the
/// `state.0` guard is dropped before locking `state.1` (never nested, never
/// reversed). Does not touch `AppStore.io_lock` or disk, so safe to call from
/// read paths (`active_provider`, `get_settings`) without lock-order inversion.
fn heal_unread_secrets_in_mirror(state: &SettingsState, secrets: &dyn SecretStore) -> usize {
    let unread = state.unread_secret_refs();
    if unread.is_empty() {
        return 0;
    }
    let mut outcomes: Vec<(String, Option<String>)> = Vec::new();
    for (base, ref_acct) in &unread {
        match secrets.get_secret(ref_acct) {
            Ok(Some(real)) => outcomes.push((base.clone(), Some(real))),
            Ok(None) => outcomes.push((base.clone(), None)),
            Err(_) => {}
        }
    }
    if !outcomes.is_empty() {
        {
            let mut m = state.0.lock();
            for (base, val) in &outcomes {
                if let Some(v) = val {
                    if let Some(field) = secret_field_mut_by_base(&mut m, base) {
                        if field.is_empty() {
                            *field = v.clone();
                        }
                    }
                }
            }
        }
        let mut u = state.1.lock();
        for (base, _) in &outcomes {
            u.remove(base);
        }
        return u.len();
    }
    state.1.lock().len()
}

/// Inline opportunistic re-read for backend getters when unread refs exist.
/// Never blocks on `STORE_WRITE_LOCK` / `io_lock`; uses `KeyringSecretStore`.
fn inline_heal_unread_secrets_for_app(app: &AppHandle, state: &SettingsState) {
    if state.unread_secret_refs().is_empty() {
        return;
    }
    let remaining = heal_unread_secrets_in_mirror(state, &KeyringSecretStore);
    if remaining == 0 {
        if let Some(store) = open_store(app) {
            store.set_secret_retry_needed(false);
            store.mark_settings_mirror_synced();
        }
    }
}

/// The secret half of [`init_settings_with_store`], free of the `AppHandle` so
/// the failure branches are unit-testable. Resolves references and migrates
/// legacy plaintext into the vault, mirrors the real values, then rewrites
/// `settings.json` in pure reference form — unless the keyring could not take
/// or give every secret. When `from_bak` is true, the commit preserves the
/// original good `.bak` (`preserve_backup = true`) so the corrupt main file is
/// NEVER rotated over `.bak`. Test entry with empty extra protection set.
#[cfg(test)]
fn startup_secret_pass(
    store: &AppStore,
    mirror: &SettingsState,
    loaded: Settings,
    from_bak: bool,
    secrets: &dyn SecretStore,
) -> bool {
    startup_secret_pass_with_protect(
        store,
        mirror,
        loaded,
        from_bak,
        secrets,
        &std::collections::BTreeSet::new(),
    )
}

fn startup_secret_pass_with_protect(
    store: &AppStore,
    mirror: &SettingsState,
    loaded: Settings,
    from_bak: bool,
    secrets: &dyn SecretStore,
    extra_protect_refs: &std::collections::BTreeSet<String>,
) -> bool {
    let (resolved, report) = resolve_and_migrate_secrets(loaded, secrets);
    *mirror.0.lock() = resolved.clone();
    mirror.set_unread_secret_refs(report.unread_refs.clone());

    if !report.failed_accounts.is_empty() {
        log::error!(
            "部分密钥迁移到系统钥匙串失败（{}），保留磁盘原值与内存密钥，下次启动重试",
            report.failed_accounts.join(", ")
        );
        // The cache still holds the plaintext these accounts were loaded with.
        store.hold_secret_scrub();
    }
    if !report.unread_accounts.is_empty() {
        log::error!(
            "有 {} 个密钥引用无法从系统钥匙串读取（{}），磁盘引用保持不变并继续重试",
            report.unread_accounts.len(),
            report.unread_accounts.join(", ")
        );
    }
    store.set_secret_retry_needed(!report.unread_accounts.is_empty());
    if !report.failed_accounts.is_empty() || !report.unread_accounts.is_empty() {
        return false;
    }

    let needs_persist = report.migrated_plaintext > 0 || report.had_refs || from_bak;
    if needs_persist {
        if let Err(e) = commit_settings_transaction_inner(
            &resolved,
            &resolved,
            store,
            mirror,
            secrets,
            false,
            &std::collections::BTreeSet::new(),
            from_bak,
            extra_protect_refs,
        ) {
            log::error!("重写引用形式的 settings.json 失败: {e}");
            // The disk still holds legacy plaintext the vault may not have
            // accepted: keep scrub off so unrelated writes cannot turn it
            // into references that resolve to nothing.
            store.hold_secret_scrub();
            return false;
        }
    }
    if report.migrated_plaintext > 0 || report.resolved_refs > 0 {
        log::info!(
            "settings secrets: migrated {} plaintext keys to OS keyring, resolved {} keyring refs",
            report.migrated_plaintext,
            report.resolved_refs
        );
    }
    true
}

// --- Tauri commands ---------------------------------------------------------

/// Return all providers (with empty api_key field, for safety) and the active id.
/// We send back the provider list but scrub API keys to avoid leaking them to
/// the frontend UI; keys are only ever used server-side.
/// Async on the wire exactly as before (`invoke("get_settings")`); the
/// `STORE_WRITE_LOCK` wait, keyring migration reads and disk `.bak` / fsync IO
/// run on a blocking worker so the main/UI thread never blocks on them
/// (R-032). `State` is looked up inside `spawn_blocking` rather than carried
/// across threads.
#[tauri::command]
pub async fn get_settings(app: AppHandle) -> SettingsView {
    tauri::async_runtime::spawn_blocking(move || {
        {
            let _guard = STORE_WRITE_LOCK.lock();
            if let Some(store) = open_store(&app) {
                ensure_settings_synced_with_store_locked(&app, &store);
            }
        }
        if let Some(state) = app.try_state::<SettingsState>() {
            inline_heal_unread_secrets_for_app(&app, &state);
            let unread = state.unread_secret_accounts();
            settings_view(&state.0.lock(), &unread)
        } else {
            settings_view(&Settings::default(), &std::collections::BTreeSet::new())
        }
    })
    .await
    .unwrap_or_else(|_| settings_view(&Settings::default(), &std::collections::BTreeSet::new()))
}

/// The frontend-facing copy of `s`: API keys replaced by the sentinel, every
/// non-secret section included. An unread saved key (memory `""` only because
/// the vault read failed) is ALSO shown as the sentinel so the UI offers
/// "unchanged" (`KEY_SENTINEL`) vs explicit clear (`""`) — never a blank box
/// that silently round-trips as a clear (M41).
fn settings_view(s: &Settings, unread: &std::collections::BTreeSet<String>) -> SettingsView {
    let mut providers = std::collections::BTreeMap::new();
    for (k, v) in s.providers.iter() {
        let mut scrubbed = v.clone();
        scrubbed.api_key = if !v.api_key.is_empty() || unread.contains(&provider_secret_account(k))
        {
            KEY_SENTINEL.to_string()
        } else {
            String::new()
        };
        providers.insert(k.clone(), scrubbed);
    }
    // Same scrubbing for external MCP server keys.
    let mut mcp_servers = std::collections::BTreeMap::new();
    for (k, v) in s.mcp_servers.iter() {
        let mut scrubbed = v.clone();
        scrubbed.api_key =
            if !v.api_key.is_empty() || unread.contains(&mcp_client_secret_account(k)) {
                KEY_SENTINEL.to_string()
            } else {
                String::new()
            };
        mcp_servers.insert(k.clone(), scrubbed);
    }
    // The local MCP server token is intentionally NOT scrubbed: the settings
    // UI shows it in plaintext so it can be copied into the client config
    // template (it is already visible in the generated configJson anyway).
    // `exposed_skills.content` is always emptied on the wire: MCP serves live
    // library content by id, and the settings UI only needs id/name/description.
    let mut mcp_server = s.mcp_server.clone();
    for skill in &mut mcp_server.exposed_skills {
        skill.content.clear();
    }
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

/// Maximum number of skills exposed to external MCP clients at once.
pub(crate) const MAX_EXPOSED_SKILLS: usize = 50;

/// Field limits, id charset/length validation, dedup-by-id (before capping)
/// and the 50-exposure cap. Shared by `normalize_mcp_server` and the save-time
/// content slimming step.
fn normalize_exposed_skills_list(list: &mut Vec<McpExposedSkill>) {
    for skill in list.iter_mut() {
        skill.id = skill.id.trim().to_string();
        skill.name = skill.name.trim().chars().take(40).collect();
        skill.description = skill.description.trim().chars().take(200).collect();
        skill.content = skill.content.trim().chars().take(8000).collect();
    }
    let mut seen_ids = std::collections::HashSet::new();
    list.retain(|s| {
        crate::storage::skill_library::is_valid_skill_id(&s.id) && seen_ids.insert(s.id.clone())
    });
    list.truncate(MAX_EXPOSED_SKILLS);
}

/// Slim `exposed_skills` so `settings.json` never carries ~400KB of skill
/// bodies:
/// - When the backend skill library is INITIALIZED: every item's `content` is
///   set to `""` (both in `SettingsState` and on disk); `name`/`description`
///   are refreshed from the library for metadata display, and MCP serves
///   content live by id via `exposed_skills_live` / `skill_library_find`.
/// - While the library is NOT YET INITIALIZED (first boot after upgrade):
///   an item whose incoming `content` is empty gets the previous snapshot's
///   `content` backfilled from `current_exposed` by id (only for ids still
///   present — unchecked ids are NEVER re-added), preserving pre-migration
///   exposure until `skills-library.json` lands.
pub(crate) fn normalize_exposed_skills_for_save(
    exposed: &mut Vec<McpExposedSkill>,
    library_initialized: bool,
    library: &[crate::storage::skill_library::SkillLibraryItem],
    current_exposed: &[McpExposedSkill],
) {
    normalize_exposed_skills_list(exposed);
    if library_initialized {
        let by_id: std::collections::HashMap<
            &str,
            &crate::storage::skill_library::SkillLibraryItem,
        > = library.iter().map(|s| (s.id.as_str(), s)).collect();
        for s in exposed.iter_mut() {
            s.content.clear();
            if let Some(lib) = by_id.get(s.id.as_str()) {
                s.name = lib.name.trim().chars().take(40).collect();
                s.description = lib.description.trim().chars().take(200).collect();
            }
        }
    } else {
        let prev: std::collections::HashMap<&str, &str> = current_exposed
            .iter()
            .map(|s| (s.id.trim(), s.content.as_str()))
            .collect();
        for s in exposed.iter_mut() {
            if s.content.is_empty() {
                if let Some(old) = prev.get(s.id.as_str()) {
                    s.content = old.trim().chars().take(8000).collect();
                }
            }
        }
    }
}

/// Listener-restart comparison for `exposed_skills` in `mcp/server.rs`
/// (`needs_restart`): compares `(id, name, description)` only, NEVER `content`
/// (skill bodies are read live from the skill library on each request, so
/// editing a skill's body never requires restarting the MCP listener).
pub fn exposed_skills_needs_restart(before: &[McpExposedSkill], after: &[McpExposedSkill]) -> bool {
    fn sig(list: &[McpExposedSkill]) -> Vec<(&str, &str, &str)> {
        list.iter()
            .map(|s| (s.id.trim(), s.name.trim(), s.description.trim()))
            .collect()
    }
    sig(before) != sig(after)
}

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
    if cfg.enabled && !cfg.api_key.chars().all(|c| c.is_ascii_graphic()) {
        return Err("MCP 令牌只能包含可见 ASCII 字符（不能有空格、换行或非 ASCII 字符）".into());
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
    normalize_exposed_skills_list(&mut cfg.exposed_skills);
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
            return Err(format!(
                "监听地址无效：{}（IPv6 地址请写成 [::1] 形式）",
                host
            ));
        }
    } else if host.starts_with('[') {
        // Already bracketed: validate the contents are a real IPv6 literal
        // (reject "[::1", "[::1]:1234", "[not-ipv6]" before bind time).
        let valid = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok());
        if !valid {
            return Err(format!(
                "监听地址无效：{}（IPv6 地址请写成 [::1] 形式）",
                host
            ));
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
    let store = open_store(app).ok_or("store unavailable")?;
    // R-027: sync a stale post-failure mirror BEFORE cloning `current`.
    ensure_mirror_for_setter(app, &store)?;
    let changed = set_active_provider_inner(&store, state.inner(), &KeyringSecretStore, &id)?;
    drop(_guard);
    if changed {
        let _ = app.emit("xbr://settings-changed", ());
    }
    Ok(())
}

/// Cross-instance-safe field-level settings commit:
/// - Inside `store.update_map` (holding `AppStore.io_lock` + cross-process file
///   lock, reading the LATEST on-disk map) re-reads latest `llm` JSON and
///   resolves its refs so `patch` applies ONLY its target field(s) onto the
///   freshest disk settings — never overwriting another instance's newly
///   committed provider/key/mcpServers with a stale local `SettingsState` clone.
/// - Syncs `next`'s versioned secrets to `secrets` BEFORE writing disk; on any
///   error inside the closure or on disk write failure, candidate, cache and
///   mirror are all left unchanged.
/// - After disk commit succeeds, updates `state` mirror + `unread_refs` to the
///   merged result and runs post-commit GC (protecting new `.bak` refs).
///
/// Lock order: caller may hold `STORE_WRITE_LOCK`; inside takes `io_lock` ->
/// `StoreFileLock` -> vault calls (NO `SettingsState` mutex held inside closure);
/// `state.0` and `state.1` locks taken briefly AFTER `update_map` returns.
struct FieldPatchOutcome<R> {
    ret: R,
    next: Settings,
    next_disk: Settings,
    effective_unread: std::collections::BTreeMap<String, String>,
    disk_current: Settings,
    disk_llm_json: Option<serde_json::Value>,
    wrote: bool,
}

fn commit_llm_field_patch<R, F>(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
    patch: F,
) -> Result<R, String>
where
    F: Fn(&Settings) -> Result<(R, Settings, bool), String>,
{
    let fallback = synced_settings_for_write(store, state, secrets)?;
    let prev_unread_refs = state.unread_secret_refs();
    let prev_bak_refs = collect_bak_secret_refs(&bak_path_for(store.path()));

    let outcome: FieldPatchOutcome<R> =
        store.update_map_with_options(false, |candidate| {
            let disk_llm_json = candidate.get(SETTINGS_KEY).cloned();
            let (disk_current, mut effective_unread) = match &disk_llm_json {
                Some(v) => {
                    let parsed = parse_llm_settings(v)?;
                    let (r, report) = resolve_and_migrate_secrets(parsed, secrets);
                    if !report.failed_accounts.is_empty() {
                        store.hold_secret_scrub();
                    }
                    let mut u = report.unread_refs;
                    // Keep any previously known unread ref not present in this parse too.
                    for (k, v) in &prev_unread_refs {
                        u.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    (r, u)
                }
                None => (fallback.clone(), prev_unread_refs.clone()),
            };
            let (ret, next, should_write) = patch(&disk_current)?;
            sync_secrets_to_keyring(&next, secrets, false)?;
            let mut nonempty_bases = std::collections::BTreeSet::new();
            for_each_secret_ref(&next, &mut |account, val| {
                if !val.is_empty() && val != KEY_SENTINEL {
                    nonempty_bases.insert(account.to_string());
                }
            });
            effective_unread.retain(|base, _| !nonempty_bases.contains(base));
            let next_disk = settings_to_disk_unread(&next, &effective_unread);
            let wrote = should_write;
            if wrote {
                let disk_value =
                    serde_json::to_value(&next_disk).map_err(|e| e.to_string())?;
                candidate.insert(SETTINGS_KEY.to_string(), disk_value);
            }
            Ok(FieldPatchOutcome {
                ret,
                next,
                next_disk,
                effective_unread,
                disk_current,
                disk_llm_json,
                wrote,
            })
        })?;

    *state.0.lock() = outcome.next;
    state.set_unread_secret_refs(outcome.effective_unread);
    store.mark_settings_mirror_synced();
    if outcome.wrote {
        store.resume_secret_scrub();
        cleanup_removed_secrets(
            &outcome.disk_current,
            &outcome.next_disk,
            &prev_unread_refs,
            &std::collections::BTreeSet::new(),
            outcome.disk_llm_json.as_ref(),
            &prev_bak_refs,
            store.path(),
            secrets,
            &std::collections::BTreeSet::new(),
        );
    }
    Ok(outcome.ret)
}

/// Core of `set_active_provider` free of `AppHandle` for unit tests with a
/// `MockSecretStore`. Returns `Ok(false)` when `id` was already active.
fn set_active_provider_inner(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
    id: &str,
) -> Result<bool, String> {
    commit_llm_field_patch(store, state, secrets, |disk_current| {
        if !disk_current.providers.contains_key(id) {
            return Err(format!("未知的模型配置：{id}"));
        }
        if disk_current.active.as_deref() == Some(id) {
            return Ok((false, disk_current.clone(), false));
        }
        let mut next = disk_current.clone();
        next.active = Some(id.to_string());
        Ok((true, next, true))
    })
}

/// Update the local MCP server settings in memory and persist them. A token
/// that is still the scrubbed sentinel ("••••••") keeps the existing value.
pub fn set_mcp_server_settings(app: &AppHandle, cfg: McpServerSettings) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let store = open_store(app).ok_or("store unavailable")?;
    // R-027: sync a stale post-failure mirror BEFORE cloning `current`.
    ensure_mirror_for_setter(app, &store)?;
    let library = crate::storage::skill_library::skill_library_snapshot(app);
    let lib_init = crate::storage::skill_library::skill_library_initialized(app);
    set_mcp_server_settings_inner(
        &store,
        state.inner(),
        &KeyringSecretStore,
        cfg,
        &library,
        lib_init,
    )?;
    drop(_guard);
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

fn set_mcp_server_settings_inner(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
    cfg: McpServerSettings,
    library: &[crate::storage::skill_library::SkillLibraryItem],
    lib_init: bool,
) -> Result<(), String> {
    commit_llm_field_patch(store, state, secrets, |disk_current| {
        let mut mcp = cfg.clone();
        if mcp.api_key == KEY_SENTINEL {
            mcp.api_key = disk_current.mcp_server.api_key.clone();
        }
        if mcp.api_key.starts_with(KEYRING_REF_PREFIX) {
            return Err("令牌不能是钥匙串引用串，请重新输入或生成令牌".into());
        }
        normalize_mcp_server(&mut mcp)?;
        normalize_exposed_skills_for_save(
            &mut mcp.exposed_skills,
            lib_init,
            library,
            &disk_current.mcp_server.exposed_skills,
        );
        let mut next = disk_current.clone();
        next.mcp_server = mcp;
        Ok(((), next, true))
    })
}

/// Persist the workspace directory (script panel) in memory and on disk.
pub fn set_workspace_dir(app: &AppHandle, dir: String) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let store = open_store(app).ok_or("store unavailable")?;
    // R-027: sync a stale post-failure mirror BEFORE cloning `current`.
    ensure_mirror_for_setter(app, &store)?;
    set_workspace_dir_inner(&store, state.inner(), &KeyringSecretStore, dir)?;
    drop(_guard);
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

fn set_workspace_dir_inner(
    store: &AppStore,
    state: &SettingsState,
    secrets: &dyn SecretStore,
    dir: String,
) -> Result<(), String> {
    commit_llm_field_patch(store, state, secrets, |disk_current| {
        let mut next = disk_current.clone();
        next.workspace_dir = Some(dir.clone());
        Ok(((), next, true))
    })
}

/// Save the full settings object from the frontend. API keys: `KEY_SENTINEL`
/// keeps the existing key (and its keyring entry); `""` explicitly clears it
/// (and removes its keyring entry after commit). Disk only ever receives
/// `keyring:` references; memory (`SettingsState`) holds the real values.
///
/// Order & failure semantics (M44):
/// 1. Merge + normalize onto a `next` clone of `current`; reject invalid
///    values before any side effect.
/// 2. Best-effort TCP bind preflight when enabling the MCP server or changing
///    its port (reduces the chance of committing a port another process owns;
///    not a transaction guarantee by itself — hence step 4).
/// 3. Atomic commit: keyring writes -> atomic disk replace -> `AppStore`
///    cache -> `SettingsState` -> broadcast `xbr://settings-changed`.
/// 4. Apply MCP runtime (`mcp::apply_if_changed`). If that fails AFTER commit,
///    run a compensating rollback restoring `previous` on disk + `AppStore`
///    cache + `SettingsState` + keyring refs, broadcast again, and try to
///    re-apply the old runtime. Only when rollback itself fails do we report
///    "配置已部分生效" — otherwise `Err` strictly means rolled back / not applied.
/// Tauri command argument name MUST stay `settings` (frontend invokes
/// `save_settings` with `{ settings }`). Payload is raw JSON so top-level
/// fields that were OMITTED preserve `current` instead of being overwritten by
/// serde `#[serde(default)]` defaults (which used to wipe `mcpServers`, clear
/// local MCP token, reset proxy/agentExec/searchEngineUrl and blank `model`).
#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    settings: serde_json::Value,
) -> Result<(), crate::error::AppError> {
    // Serialize full settings saves against `apply_mcp_server` (which also
    // holds this lock and may persist an auto-generated token): held from
    // before ANY persistence through `apply_if_changed` and failure rollback.
    // Lock order: mcp_config_write_lock -> lifecycle_lock / STORE_WRITE_LOCK.
    // Never acquire this lock inside `save_settings_inner` or `apply_if_changed`
    // (would re-enter and deadlock).
    let _mcp_cfg_guard = crate::mcp::mcp_config_write_lock().lock().await;
    let app2 = app.clone();
    let (previous, committed_mcp) =
        tauri::async_runtime::spawn_blocking(move || save_settings_inner(&app2, settings))
            .await
            .map_err(crate::error::AppError::from)??;

    let mcp_before = previous.mcp_server.clone();
    match crate::mcp::apply_if_changed(app.clone(), mcp_before.clone()).await {
        Ok(()) => Ok(()),
        Err(apply_err) => {
            let mcp_failed_after = app
                .try_state::<SettingsState>()
                .map(|s| s.0.lock().mcp_server.clone())
                .unwrap_or_else(|| committed_mcp.clone());
            let app_rb = app.clone();
            let rollback_disk = tauri::async_runtime::spawn_blocking(move || {
                rollback_settings_inner(&app_rb, &mcp_before, &committed_mcp)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            // Restore old runtime relative to the failed attempted config.
            let rollback_runtime = crate::mcp::apply_if_changed(app, mcp_failed_after).await;
            Err(compensation_error(
                &apply_err,
                rollback_disk,
                rollback_runtime,
            ))
        }
    }
}

fn compensation_error(
    apply_err: &crate::error::AppError,
    rollback_disk: Result<(), String>,
    rollback_runtime: Result<(), crate::error::AppError>,
) -> crate::error::AppError {
    match (rollback_disk, rollback_runtime) {
        (Ok(()), Ok(())) => crate::error::AppError::new(
            apply_err.code,
            format!("{}（已自动回滚到保存前的配置，未生效）", apply_err.message),
        ),
        (disk_res, rt_res) => {
            let mut msg = format!(
                "保存后应用 MCP 运行时失败（{}）。配置已部分生效，自动回滚未完全成功，请重新加载设置",
                apply_err.message
            );
            if let Err(e) = disk_res {
                msg.push_str(&format!("；配置回滚失败：{e}"));
            }
            if let Err(e) = rt_res {
                msg.push_str(&format!("；旧服务恢复失败：{e}"));
            }
            crate::error::AppError::io(msg)
        }
    }
}

/// Scope a failed-MCP-apply compensation to what THIS save could have broken:
/// only the local `mcp_server` block, and only while it is still the exact
/// `mcp_server` this save committed. Concurrent provider/proxy/active/MCP-client
/// edits saved after us are NEVER reverted; if a newer save already moved
/// `mcp_server` on, rollback is skipped (`None`) because newer config won.
fn mcp_server_eq(a: &McpServerSettings, b: &McpServerSettings) -> bool {
    // `McpServerSettings` intentionally has no `PartialEq` derive (it holds
    // `ExecutionMode` etc.); compare its serialized shape, which is the exact
    // field set persisted and applied.
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

fn scoped_rollback_target(
    current_now: &Settings,
    previous_mcp: &McpServerSettings,
    expected_committed_mcp: &McpServerSettings,
) -> Option<Settings> {
    if !mcp_server_eq(&current_now.mcp_server, expected_committed_mcp) {
        return None;
    }
    let mut target = current_now.clone();
    target.mcp_server = previous_mcp.clone();
    Some(target)
}

fn rollback_settings_inner(
    app: &AppHandle,
    previous_mcp: &McpServerSettings,
    expected_committed_mcp: &McpServerSettings,
) -> Result<(), String> {
    let _guard = STORE_WRITE_LOCK.lock();
    let store = open_store(app).ok_or("store unavailable")?;
    ensure_mirror_for_setter(app, &store)?;
    let current_now = app
        .try_state::<SettingsState>()
        .map(|s| s.0.lock().clone())
        .ok_or("settings state unavailable")?;
    let Some(target) = scoped_rollback_target(&current_now, previous_mcp, expected_committed_mcp)
    else {
        log::warn!("跳过本地 MCP 配置补偿回滚：保存后已有更新配置覆盖 mcp_server");
        return Ok(());
    };
    // Strict keyring errors on rollback too (H08): versioned vault entries
    // never overwrite the currently live ones, and a failed vault write must
    // abort rather than write refs to missing vault values on disk.
    persist_settings_locked(app, &current_now, &target, &KeyringSecretStore, false)?;
    drop(_guard);
    crate::mcp::sync_settings(app);
    let _ = app.emit("xbr://settings-changed", ());
    Ok(())
}

/// Best-effort preflight bind when enabling MCP or changing its port. Skips
/// the check when the endpoint port is unchanged on an already-enabled server
/// because OUR OWN running listener may legitimately hold that socket (an
/// unconditional bind check would falsely reject every unrelated save).
fn preflight_mcp_bind(before: &McpServerSettings, after: &McpServerSettings) -> Result<(), String> {
    if !after.enabled || (before.enabled && before.port == after.port) {
        return Ok(());
    }
    let host = after
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&after.host);
    match std::net::TcpListener::bind((host, after.port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(e) => Err(format!(
            "MCP 监听地址 {}:{} 当前无法绑定（端口可能被其他程序占用）：{e}。配置未保存",
            after.host, after.port
        )),
    }
}

/// Whether the external MCP server map changed in any id, URL or API key
/// (display-name-only edits are ignored by the client, so they keep approvals).
fn mcp_servers_changed(
    before: &std::collections::BTreeMap<String, McpServerConfig>,
    after: &std::collections::BTreeMap<String, McpServerConfig>,
) -> bool {
    before.len() != after.len()
        || before.iter().any(|(id, b)| {
            !after
                .get(id)
                .is_some_and(|a| b.url == a.url && b.api_key == a.api_key)
        })
}

/// Raw incoming keys are inspected BEFORE `merge_settings` turns `KEY_SENTINEL`
/// into the current memory value (`""` for unread keys): sentinel means keep,
/// exact `""` means clear, and absence from the map means the provider/MCP
/// server was removed (both must drop the saved unread vault ref post-commit).
fn explicit_unread_clears(
    current: &Settings,
    incoming: &Settings,
    prev_unread_refs: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for id in current.providers.keys() {
        let base = provider_secret_account(id);
        if prev_unread_refs.contains_key(&base)
            && incoming
                .providers
                .get(id)
                .is_none_or(|p| p.api_key.is_empty())
        {
            out.insert(base);
        }
    }
    for id in current.mcp_servers.keys() {
        let base = mcp_client_secret_account(id);
        if prev_unread_refs.contains_key(&base)
            && incoming
                .mcp_servers
                .get(id)
                .is_none_or(|m| m.api_key.is_empty())
        {
            out.insert(base);
        }
    }
    if prev_unread_refs.contains_key(MCP_LOCAL_SECRET_ACCOUNT)
        && incoming.mcp_server.api_key.is_empty()
    {
        out.insert(MCP_LOCAL_SECRET_ACCOUNT.to_string());
    }
    out
}

/// Merge + normalize + atomic commit inside `STORE_WRITE_LOCK`. Returns the
/// pre-save `previous` settings so async `save_settings` can roll back to
/// them if `apply_if_changed` fails after commit.
fn merge_json_object_onto(
    base: &serde_json::Value,
    patch: &serde_json::Value,
) -> Result<serde_json::Value, crate::error::AppError> {
    let patch_obj = patch
        .as_object()
        .ok_or_else(|| crate::error::AppError::invalid("配置分段必须是 JSON 对象"))?;
    let mut merged = base.as_object().cloned().unwrap_or_default();
    for (k, v) in patch_obj {
        merged.insert(k.clone(), v.clone());
    }
    Ok(serde_json::Value::Object(merged))
}

/// Build a full `Settings` from a sparse top-level JSON payload WITHOUT
/// sentinel backfill (caller runs `merge_settings` next):
/// - Top-level key ABSENT -> inherit `current`'s section untouched (inherited
///   provider / MCP server keys are marked `KEY_SENTINEL` so they neither clear
///   keys nor drop `unread_refs` during `explicit_unread_clears`).
/// - `providers` / `mcpServers` PRESENT -> whole-map replacement (`{}` clears).
///   Omitted provider `model` inherits `current` same-id `model` (validated
///   non-empty later by `merge_settings`, never silently written as `""`);
///   omitted item `apiKey` defaults to `KEY_SENTINEL` (keep current key).
/// - `mcpServer` / `proxy` / `agentExec` PRESENT -> field-level overlay onto
///   `current`'s section (explicit `apiKey: ""` clears token; omitted inner
///   fields like port / exposedTools are not reset to serde defaults).
fn sparse_effective_settings(
    current: &Settings,
    raw: &serde_json::Value,
) -> Result<Settings, crate::error::AppError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| crate::error::AppError::invalid("settings 必须是 JSON 对象"))?;
    let mut effective = current.clone();

    if let Some(pv) = obj.get("providers") {
        let pmap = pv
            .as_object()
            .ok_or_else(|| crate::error::AppError::invalid("providers 必须是对象"))?;
        let mut providers = std::collections::BTreeMap::new();
        for (id, item) in pmap {
            let item_obj = item
                .as_object()
                .ok_or_else(|| crate::error::AppError::invalid(format!("模型配置「{id}」必须是对象")))?;
            let mut norm = serde_json::Map::new();
            for (k, v) in item_obj {
                norm.insert(k.clone(), v.clone());
            }
            fold_secret_key_alias(&mut norm);
            if !norm.contains_key("apiKey") {
                norm.insert("apiKey".to_string(), serde_json::json!(KEY_SENTINEL));
            }
            if !norm.contains_key("model") {
                if let Some(cur) = current.providers.get(id) {
                    norm.insert("model".to_string(), serde_json::json!(cur.model));
                }
            }
            let p: ProviderConfig = serde_json::from_value(serde_json::Value::Object(norm))
                .map_err(|e| crate::error::AppError::invalid(format!("模型配置「{id}」无效：{e}")))?;
            providers.insert(id.clone(), p);
        }
        effective.providers = providers;
    } else {
        for p in effective.providers.values_mut() {
            p.api_key = KEY_SENTINEL.to_string();
        }
    }
    // Sparse/save contract: never persist an empty `model` silently (missing
    // `model` inherited current same-id model above; still empty -> reject).
    for (id, p) in &effective.providers {
        if p.model.trim().is_empty() {
            return Err(crate::error::AppError::invalid(format!(
                "模型配置{} 的模型名称（model）不能为空",
                provider_label(id, p)
            )));
        }
    }

    let mcp_val = obj.get("mcpServers").or_else(|| obj.get("mcp_servers"));
    if let Some(mv) = mcp_val {
        let mmap = mv
            .as_object()
            .ok_or_else(|| crate::error::AppError::invalid("mcpServers 必须是对象"))?;
        let mut servers = std::collections::BTreeMap::new();
        for (id, item) in mmap {
            let item_obj = item
                .as_object()
                .ok_or_else(|| crate::error::AppError::invalid(format!("MCP 服务器「{id}」必须是对象")))?;
            let mut norm = serde_json::Map::new();
            for (k, v) in item_obj {
                norm.insert(k.clone(), v.clone());
            }
            fold_secret_key_alias(&mut norm);
            if !norm.contains_key("apiKey") {
                norm.insert("apiKey".to_string(), serde_json::json!(KEY_SENTINEL));
            }
            let m: McpServerConfig = serde_json::from_value(serde_json::Value::Object(norm))
                .map_err(|e| crate::error::AppError::invalid(format!("MCP 服务器「{id}」无效：{e}")))?;
            servers.insert(id.clone(), m);
        }
        effective.mcp_servers = servers;
    } else {
        for m in effective.mcp_servers.values_mut() {
            m.api_key = KEY_SENTINEL.to_string();
        }
    }

    if let Some(av) = obj.get("active") {
        effective.active = if av.is_null() {
            None
        } else if let Some(s) = av.as_str() {
            Some(s.to_string())
        } else {
            return Err(crate::error::AppError::invalid("active 必须是字符串或 null"));
        };
    }

    if let Some(ms) = obj.get("mcpServer").or_else(|| obj.get("mcp_server")) {
        let mut ms_norm = serde_json::Map::new();
        let ms_obj = ms
            .as_object()
            .ok_or_else(|| crate::error::AppError::invalid("mcpServer 必须是对象"))?;
        for (k, v) in ms_obj {
            ms_norm.insert(k.clone(), v.clone());
        }
        fold_secret_key_alias(&mut ms_norm);
        let merged = merge_json_object_onto(
            &serde_json::to_value(&current.mcp_server).unwrap_or_default(),
            &serde_json::Value::Object(ms_norm),
        )?;
        effective.mcp_server = serde_json::from_value(merged)
            .map_err(|e| crate::error::AppError::invalid(format!("mcpServer 无效：{e}")))?;
    }

    if let Some(px) = obj.get("proxy") {
        let merged = merge_json_object_onto(
            &serde_json::to_value(&current.proxy).unwrap_or_default(),
            px,
        )?;
        effective.proxy = serde_json::from_value(merged)
            .map_err(|e| crate::error::AppError::invalid(format!("proxy 无效：{e}")))?;
    }

    if let Some(ae) = obj.get("agentExec") {
        let merged = merge_json_object_onto(
            &serde_json::to_value(&current.agent_exec).unwrap_or_default(),
            ae,
        )?;
        effective.agent_exec = serde_json::from_value(merged)
            .map_err(|e| crate::error::AppError::invalid(format!("agentExec 无效：{e}")))?;
    }

    if let Some(se) = obj.get("searchEngineUrl") {
        effective.search_engine_url = if se.is_null() {
            None
        } else if let Some(s) = se.as_str() {
            Some(s.to_string())
        } else {
            return Err(crate::error::AppError::invalid(
                "searchEngineUrl 必须是字符串或 null".to_string(),
            ));
        };
    }

    Ok(effective)
}

/// Pure sparse-merge entry point: apply ONLY top-level fields present in `raw`
/// onto `current`, preserving omitted sections (`mcpServers`, `mcpServer`
/// token, `proxy`, `agentExec`, `searchEngineUrl`, `workspaceDir`) and existing
/// same-id `model` when a sparse provider omits `model`. Shares
/// `merge_settings` validation / sentinel / normalization rules. `workspaceDir`
/// is owned by `set_workspace_dir` and always preserved here.
pub fn merge_sparse_settings(
    current: &Settings,
    raw: &serde_json::Value,
) -> Result<Settings, crate::error::AppError> {
    let effective = sparse_effective_settings(current, raw)?;
    let mut merged = current.clone();
    merge_settings(&mut merged, effective)?;
    Ok(merged)
}

fn save_settings_inner(
    app: &AppHandle,
    settings: serde_json::Value,
) -> Result<(Settings, McpServerSettings), crate::error::AppError> {
    let state = app
        .try_state::<SettingsState>()
        .ok_or("settings state unavailable")?;
    let _guard = STORE_WRITE_LOCK.lock();
    let store = open_store(app).ok_or_else(|| crate::error::AppError::io("store unavailable"))?;
    ensure_mirror_for_setter(app, &store).map_err(crate::error::AppError::from)?;
    let current = state.0.lock().clone();
    // M41: inspect PRE-sentinel-backfill incoming keys BEFORE merge so omitted
    // sections (inherited with KEY_SENTINEL) keep unread refs while explicit
    // `""` / `{}` clear them. Top-level absent sections never wipe current.
    let prev_unread_refs = state.unread_secret_refs();
    let effective = sparse_effective_settings(&current, &settings)?;
    let explicit_cleared_unread = explicit_unread_clears(&current, &effective, &prev_unread_refs);

    let mut next = current.clone();
    merge_settings(&mut next, effective)?;
    let library = crate::storage::skill_library::skill_library_snapshot(app);
    let lib_init = crate::storage::skill_library::skill_library_initialized(app);
    normalize_exposed_skills_for_save(
        &mut next.mcp_server.exposed_skills,
        lib_init,
        &library,
        &current.mcp_server.exposed_skills,
    );
    preflight_mcp_bind(&current.mcp_server, &next.mcp_server)
        .map_err(crate::error::AppError::invalid)?;
    persist_settings_locked_with_clears(
        app,
        &current,
        &next,
        &KeyringSecretStore,
        false,
        &explicit_cleared_unread,
    )
    .map_err(crate::error::AppError::from)?;
    // External MCP server configs changed: previously cached first-use tool
    // approvals belong to the old server set/endpoints and must not carry over.
    if mcp_servers_changed(&current.mcp_servers, &next.mcp_servers) {
        crate::agent::mcp_client::clear_tool_approvals();
    }
    drop(_guard);
    // Tell every window to reload so a provider/model/proxy change applies
    // everywhere, not just in the window that saved it.
    let _ = app.emit("xbr://settings-changed", ());
    let committed_mcp = next.mcp_server.clone();
    Ok((current, committed_mcp))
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

fn canonical_http_url(raw: &str, strip_chat_endpoint: bool) -> Option<String> {
    let mut url = url::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().unwrap_or("").is_empty() {
        return None;
    }
    // Remove explicit default port (`Url` also normalizes this for special
    // schemes, doing it explicitly keeps identity clear and version-proof).
    let known_default = match url.scheme() {
        "http" => Some(80u16),
        "https" => Some(443u16),
        _ => None,
    };
    if let Some(p) = url.port() {
        if Some(p) == known_default {
            let _ = url.set_port(None);
        }
    }
    // Fragments are never sent in HTTP requests.
    url.set_fragment(None);
    if strip_chat_endpoint {
        // Operate on PATH only (`Url::set_path` preserves query separately) so
        // `/chat/completions` or trailing `/` inside a query value is never cut.
        const ENDPOINT: &str = "/chat/completions";
        let mut path = url.path().trim_end_matches('/').to_string();
        if path.to_ascii_lowercase().ends_with(ENDPOINT) {
            path = path[..path.len() - ENDPOINT.len()].trim_end_matches('/').to_string();
        }
        url.set_path(&path);
    }
    Some(url.as_str().to_string())
}

/// Canonical provider endpoint identity matching `llm::openai::chat_completions_url`
/// path rules: lowercase scheme/host (via `Url`), default port removed, fragment
/// ignored, path trailing `/` and trailing `/chat/completions` stripped from the
/// PATH ONLY (never from query), query (`api-version`, …) preserved. Invalid /
/// non-http(s) / empty-host strings get a distinct non-aliasing fallback.
pub(crate) fn canonical_base_url(raw: &str) -> String {
    canonical_http_url(raw, true).unwrap_or_else(|| format!("invalid:{}", raw.trim()))
}

/// Canonical external MCP endpoint identity: `Url`-normalized scheme/host and
/// default port, fragment removed, query and PATH trailing slash PRESERVED
/// (`/mcp` and `/mcp/` are different routes and must NOT be folded).
/// Exported `pub(crate)` for `agent::mcp_client::test_mcp_server` sentinel check.
pub(crate) fn canonical_mcp_url(raw: &str) -> String {
    canonical_http_url(raw, false).unwrap_or_else(|| format!("invalid:{}", raw.trim()))
}

/// The manual-proxy precondition of `proxy::webview_args`: backend HTTP and
/// WebView2 now both fail closed on an unusable Manual proxy (never silently
/// fall back to system/direct), and rejecting it at save time surfaces the
/// config error directly in the settings dialog.
fn validate_proxy(proxy: &ProxySettings) -> Result<(), crate::error::AppError> {
    if proxy.mode != ProxyMode::Manual {
        return Ok(());
    }
    // Keep save-time validation identical to runtime validation: otherwise a
    // scheme such as `ftp` can be persisted and later fail closed on every tab.
    crate::proxy::manual_proxy_url(proxy)
        .map(|_| ())
        .map_err(|e| crate::error::AppError::invalid(format!("手动代理配置无效：{e}")))
}

/// Fold the settings the frontend sent onto `current` (the in-memory mirror
/// of what is on disk): everything the page owns is overwritten, what it
/// must never carry is preserved. Every invalid value is rejected BEFORE
/// anything is written. Called on a copy by [`merged_settings`] — a rejected
/// save must leave the mirror exactly as it was.
/// L13: provider / external-MCP map keys become keyring account segments and
/// map keys. Reject blank, untrimmed, or control-char ids, and ids that collide
/// case-insensitively (`P1` vs `p1`) so keyring accounts / UI lookups cannot
/// alias two different entries onto one credential.
fn validate_secret_map_ids<T>(
    map: &std::collections::BTreeMap<String, T>,
    label: &str,
) -> Result<(), crate::error::AppError> {
    let mut lower_seen = std::collections::HashSet::new();
    for k in map.keys() {
        if k.is_empty() || k != k.trim() || k.chars().any(char::is_control) {
            return Err(crate::error::AppError::invalid(format!(
                "{label}的 id 无效（不能为空、首尾空白或含控制字符）：{k:?}"
            )));
        }
        if !lower_seen.insert(k.to_ascii_lowercase()) {
            return Err(crate::error::AppError::invalid(format!(
                "{label}的 id 存在大小写冲突（不区分大小写须唯一）：「{k}」"
            )));
        }
    }
    Ok(())
}

fn merge_settings(
    current: &mut Settings,
    mut settings: Settings,
) -> Result<(), crate::error::AppError> {
    validate_secret_map_ids(&settings.providers, "模型配置")?;
    validate_secret_map_ids(&settings.mcp_servers, "MCP 服务器")?;
    if let Some(active) = settings.active.as_deref() {
        if !settings.providers.contains_key(active) {
            return Err(crate::error::AppError::invalid(format!(
                "激活的模型提供方不存在：「{active}」，请先保存该模型配置或取消激活"
            )));
        }
    }
    for (id, p) in settings.providers.iter_mut() {
        p.base_url = normalize_base_url(&p.base_url).map_err(|e| {
            crate::error::AppError::invalid(format!(
                "模型配置{} 的 Base URL 无效：{e}",
                provider_label(id, p)
            ))
        })?;
    }
    // Keyring reference strings are an on-disk representation only — never
    // accept them from IPC as if they were a user's typed API key. Validate
    // BEFORE mutating `current` so a rejected merge changes nothing.
    for (k, p) in settings.providers.iter() {
        if p.api_key.starts_with(KEYRING_REF_PREFIX) {
            return Err(crate::error::AppError::invalid(format!(
                "模型配置{} 的密钥格式无效，请重新输入 API Key",
                provider_label(k, p)
            )));
        }
    }
    for (k, m) in settings.mcp_servers.iter_mut() {
        let parsed_url = url::Url::parse(m.url.trim()).map_err(|_| {
            crate::error::AppError::invalid(format!(
                "MCP 服务器「{k}」的 URL 不是合法的 http/https 地址"
            ))
        })?;
        if !matches!(parsed_url.scheme(), "http" | "https")
            || parsed_url.host_str().unwrap_or("").is_empty()
        {
            return Err(crate::error::AppError::invalid(format!(
                "MCP 服务器「{k}」的 URL 必须是 http/https 地址"
            )));
        }
        // Store the canonical URL (lowercase scheme/host, default port removed,
        // fragment removed, path trailing slash preserved) so comparison and
        // the URL actually connected to are identical.
        m.url = canonical_mcp_url(&m.url);
        if m.api_key.starts_with(KEYRING_REF_PREFIX) {
            return Err(crate::error::AppError::invalid(format!(
                "MCP 服务器「{k}」的密钥格式无效，请重新输入密钥"
            )));
        }
    }
    if settings.mcp_server.api_key.starts_with(KEYRING_REF_PREFIX) {
        return Err(crate::error::AppError::invalid(
            "本地 MCP 令牌格式无效，请重新输入或生成令牌",
        ));
    }

    validate_proxy(&settings.proxy)?;

    // R-003: KEY_SENTINEL ("unchanged key") may ONLY reuse an existing key when
    // the target endpoint is unchanged. Otherwise the old credential would be
    // sent to a different host/path. Validate BEFORE mutating `current` so a
    // rejected save leaves `current` untouched.
    for (k, v) in settings.providers.iter() {
        if v.api_key == KEY_SENTINEL {
            if let Some(existing) = current.providers.get(k) {
                if canonical_base_url(&v.base_url) != canonical_base_url(&existing.base_url) {
                    return Err(crate::error::AppError::invalid(format!(
                        "模型配置{} 的 Base URL 已变更，不能沿用原 API Key，请重新输入 API Key",
                        provider_label(k, v)
                    )));
                }
            }
        }
    }
    for (k, m) in settings.mcp_servers.iter() {
        if m.api_key == KEY_SENTINEL {
            if let Some(existing) = current.mcp_servers.get(k) {
                if canonical_mcp_url(&m.url) != canonical_mcp_url(&existing.url) {
                    return Err(crate::error::AppError::invalid(format!(
                        "MCP 服务器「{k}」的 URL 已变更，不能沿用原密钥，请重新输入密钥"
                    )));
                }
            }
        }
    }

    // Preserve API keys that the UI scrubbed (`KEY_SENTINEL` = unchanged).
    // Explicit `""` = user cleared the key (falls through to insert `""` and
    // post-commit cleanup removes its keyring entry).
    for (k, v) in settings.providers.iter() {
        if v.api_key == KEY_SENTINEL {
            let mut fixed = v.clone();
            fixed.api_key = current
                .providers
                .get(k)
                .map(|existing| existing.api_key.clone())
                .unwrap_or_default();
            current.providers.insert(k.clone(), fixed);
            continue;
        }
        current.providers.insert(k.clone(), v.clone());
    }
    // Same for MCP server keys.
    for (k, v) in settings.mcp_servers.iter() {
        if v.api_key == KEY_SENTINEL {
            let mut fixed = v.clone();
            fixed.api_key = current
                .mcp_servers
                .get(k)
                .map(|existing| existing.api_key.clone())
                .unwrap_or_default();
            current.mcp_servers.insert(k.clone(), fixed);
            continue;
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
    // Unread keys left as "" by a transient vault read failure get an inline
    // re-read chance here so LLM calls recover without waiting for restart.
    inline_heal_unread_secrets_for_app(app, &state);
    let s = state.0.lock();
    let active = s.active.as_ref()?;
    s.providers.get(active).cloned()
}

/// Look up a specific provider by id (with real API key). Used by the runtime
/// model selector so a chat/agent call can target a chosen provider without
/// mutating the global `active` field.
pub fn provider_by_id(app: &AppHandle, id: &str) -> Option<ProviderConfig> {
    let state = app.try_state::<SettingsState>()?;
    inline_heal_unread_secrets_for_app(app, &state);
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
    if let Some(state) = app.try_state::<SettingsState>() {
        inline_heal_unread_secrets_for_app(app, &state);
    }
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
        map.insert(
            "s1".into(),
            McpServerConfig {
                name: "A".into(),
                url: "https://a.example/mcp".into(),
                api_key: "k".into(),
            },
        );
        let mut renamed = map.clone();
        renamed.get_mut("s1").unwrap().name = "B".into();
        assert!(
            !mcp_servers_changed(&map, &renamed),
            "display name edit keeps approvals"
        );
        let mut url_edit = map.clone();
        url_edit.get_mut("s1").unwrap().url = "https://b.example/mcp".into();
        assert!(mcp_servers_changed(&map, &url_edit));
        let mut key_edit = map.clone();
        key_edit.get_mut("s1").unwrap().api_key = "k2".into();
        assert!(mcp_servers_changed(&map, &key_edit));
        assert!(mcp_servers_changed(
            &map,
            &std::collections::BTreeMap::new()
        ));
        assert!(mcp_servers_changed(
            &std::collections::BTreeMap::new(),
            &map
        ));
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

    #[tokio::test(flavor = "current_thread")]
    async fn mcp_config_write_lock_is_shared_and_mutually_exclusive() {
        // `save_settings` holds this exact shared mutex across persist +
        // `apply_if_changed` + rollback so `apply_mcp_server` token persistence
        // cannot interleave with a full save. Verify singleton mutual exclusion.
        let guard = crate::mcp::mcp_config_write_lock().lock().await;
        assert!(
            crate::mcp::mcp_config_write_lock().try_lock().is_err(),
            "shared MCP config lock must exclude concurrent holders"
        );
        drop(guard);
        let guard2 = crate::mcp::mcp_config_write_lock()
            .try_lock()
            .expect("lock released after guard drop");
        drop(guard2);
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
        let v = serde_json::to_value(settings_view(&s, &std::collections::BTreeSet::new()))
            .expect("view serializes");
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(
            keys.contains(&"agentExec"),
            "wire key is agentExec: {keys:?}"
        );
        assert!(
            v.get("agent_exec").is_none(),
            "no snake_case key on the wire"
        );
        assert_eq!(v["agentExec"]["mode"], "whitelist");
        assert_eq!(
            v["agentExec"]["autoApprove"],
            serde_json::json!(["click", "fill"])
        );
        assert!(v["agentExec"].get("auto_approve").is_none());
    }

    #[test]
    fn agent_exec_round_trips_through_the_saved_shape() {
        // What the settings page sends (camelCase, like every other key).
        let sent: Settings = serde_json::from_value(serde_json::json!({
            "active": "p1",
            "providers": { "p1": { "baseUrl": "https://api.openai.com/v1" } },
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
        assert_eq!(
            on_disk["agentExec"]["autoApprove"],
            serde_json::json!(["click", " fill"])
        );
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
            ProviderConfig {
                api_key: "sk-real".into(),
                ..provider("https://api.openai.com/v1")
            },
        );
        current.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1/mcp".into(),
                api_key: "tok".into(),
            },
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

    #[test]
    fn r003_sentinel_reuse_rejected_when_provider_or_mcp_endpoint_changes() {
        let mut current = Settings::default();
        current.providers.insert(
            "p1".into(),
            ProviderConfig {
                api_key: "sk-real".into(),
                ..provider("https://api.openai.com/v1")
            },
        );
        current.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1:9999/mcp".into(),
                api_key: "tok".into(),
            },
        );

        // Equivalent after normalization: trailing slash / full endpoint suffix
        // on provider; whitespace + ignored fragment on MCP url (path trailing
        // slash is NOT folded) -> sentinel still allowed.
        let mut keep_equiv = current.clone();
        let sent_equiv = Settings {
            providers: [(
                "p1".to_string(),
                ProviderConfig {
                    api_key: KEY_SENTINEL.into(),
                    ..provider(" https://api.openai.com/v1/chat/completions/ ")
                },
            )]
            .into_iter()
            .collect(),
            mcp_servers: [(
                "m1".to_string(),
                McpServerConfig {
                    name: "m".into(),
                    url: "  http://127.0.0.1:9999/mcp#tools  ".into(),
                    api_key: KEY_SENTINEL.into(),
                },
            )]
            .into_iter()
            .collect(),
            ..Settings::default()
        };
        merge_settings(&mut keep_equiv, sent_equiv.clone()).expect("same endpoint keeps key");
        assert_eq!(keep_equiv.providers["p1"].api_key, "sk-real");
        assert_eq!(keep_equiv.mcp_servers["m1"].api_key, "tok");

        // MCP path trailing slash is a DIFFERENT route (`/mcp/` vs `/mcp`):
        // sentinel reuse must be rejected.
        let mut sent_slash_m = sent_equiv.clone();
        sent_slash_m.mcp_servers.get_mut("m1").unwrap().url =
            "http://127.0.0.1:9999/mcp/".into();
        let mut cur_for_slash = current.clone();
        assert_eq!(
            merge_settings(&mut cur_for_slash, sent_slash_m)
                .unwrap_err()
                .code,
            AppErrorCode::InvalidInput
        );

        // Provider Base URL changed + sentinel: rejected InvalidInput and
        // `current` is NOT partially mutated.
        let before = json_of(&current);
        let mut sent_bad_p = sent_equiv.clone();
        sent_bad_p.providers.get_mut("p1").unwrap().base_url = "https://evil.example/v1".into();
        let err = merge_settings(&mut current, sent_bad_p).unwrap_err();
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        assert!(err.message.contains("API Key"), "{err}");
        assert_eq!(json_of(&current), before, "rejected merge changes nothing");

        // MCP URL changed (different host or port) + sentinel: rejected.
        let mut sent_bad_m = sent_equiv.clone();
        sent_bad_m.mcp_servers.get_mut("m1").unwrap().url = "https://evil.example/mcp".into();
        let err = merge_settings(&mut current, sent_bad_m).unwrap_err();
        assert_eq!(err.code, AppErrorCode::InvalidInput);
        assert!(err.message.contains("重新输入密钥"), "{err}");
        assert_eq!(json_of(&current), before);

        // New typed API key with the new Base URL (NOT sentinel) is accepted.
        let mut sent_new_key = sent_equiv.clone();
        {
            let p = sent_new_key.providers.get_mut("p1").unwrap();
            p.base_url = "https://new-host.example/v1".into();
            p.api_key = "sk-brand-new".into();
        }
        sent_new_key.mcp_servers.get_mut("m1").unwrap().api_key = "tok-brand-new".into();
        let mut applied = current.clone();
        merge_settings(&mut applied, sent_new_key).expect("typed new keys save fine");
        assert_eq!(applied.providers["p1"].api_key, "sk-brand-new");
        assert_eq!(applied.mcp_servers["m1"].api_key, "tok-brand-new");

        // Brand-new provider id with sentinel (nothing stored for it yet):
        // resolves to empty key (no key to leak, never sentinel on disk).
        let mut sent_new_id = Settings::default();
        sent_new_id.providers.insert(
            "fresh".into(),
            ProviderConfig {
                api_key: KEY_SENTINEL.into(),
                ..provider("https://api.openai.com/v1")
            },
        );
        merge_settings(&mut current, sent_new_id).expect("new id with sentinel merges to empty");
        assert_eq!(current.providers["fresh"].api_key, "");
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
        for bad in [
            "",
            "  ",
            "api.openai.com/v1",
            "ftp://api.openai.com/v1",
            "chat/completions",
        ] {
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
        assert_eq!(
            current.providers["p1"].base_url,
            "https://api.openai.com/v1"
        );
    }

    #[test]
    fn rejected_save_leaves_the_mirror_untouched() {
        let mut current = Settings::default();
        merge_settings(
            &mut current,
            incoming(&[("p1", "https://api.openai.com/v1")]),
        )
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
        assert!(
            err.message.contains("p2"),
            "names the offending provider: {}",
            err.message
        );
        assert_eq!(json_of(&current), before, "a rejected save changes nothing");
    }

    #[test]
    fn rejected_provider_is_named_by_key_when_the_name_cannot() {
        let renamed = ProviderConfig {
            name: "智谱 GLM".into(),
            ..provider("bad")
        };
        assert_eq!(provider_label("glm", &renamed), "「智谱 GLM」(glm)");
        // No name at all: the key alone.
        let unnamed = ProviderConfig {
            name: String::new(),
            ..provider("bad")
        };
        assert_eq!(provider_label("glm", &unnamed), "「glm」");
        // A new provider is named after its key: "「glm」(glm)" would repeat it.
        let keyed = ProviderConfig {
            name: "glm".into(),
            ..provider("bad")
        };
        assert_eq!(provider_label("glm", &keyed), "「glm」");
    }

    #[test]
    fn the_save_path_writes_the_merged_copy_before_it_becomes_the_mirror() {
        let dir = temp_test_dir("commit-order");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let current = incoming(&[("p1", "https://api.openai.com/v1")]);
        commit_settings_transaction(
            &Settings::default(),
            &current,
            &store,
            &mirror,
            &secrets,
            false,
        )
        .expect("initial commit");
        assert_eq!(mirror.0.lock().providers.len(), 1);

        let mut next = mirror.0.lock().clone();
        merge_settings(
            &mut next,
            incoming(&[
                ("p1", "https://api.openai.com/v1"),
                ("p2", "https://api.openai.com/v1"),
            ]),
        )
        .expect("valid settings merge");

        // While merge/mutate runs, the live mirror still has the old value.
        assert_eq!(mirror.0.lock().providers.len(), 1);
        commit_settings_transaction(&current, &next, &store, &mirror, &secrets, false)
            .expect("atomic commit");
        assert_eq!(
            mirror.0.lock().providers.len(),
            2,
            "mirror updated only after commit"
        );

        // Persisted disk value matches next's normalized merge (refs for keys).
        let on_disk: Settings =
            serde_json::from_value(store.get(SETTINGS_KEY).expect("llm key stored"))
                .expect("disk llm parses");
        assert_eq!(on_disk.providers.len(), next.providers.len());
        let _ = std::fs::remove_dir_all(&dir);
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
        manual.host = "127.0.0.1".into();
        manual.port = 7890;
        manual.scheme = "ftp".into();
        assert_eq!(
            validate_proxy(&manual).unwrap_err().code,
            AppErrorCode::InvalidInput,
            "unsupported manual proxy scheme must be rejected at save time"
        );

        // System / Off need no host or port: the form sends 0 for an empty port.
        for mode in [ProxyMode::System, ProxyMode::Off] {
            let loose = ProxySettings {
                mode,
                host: String::new(),
                port: 0,
                ..ProxySettings::default()
            };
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

    #[test]
    fn merge_rejects_invalid_external_mcp_url() {
        let mut current = Settings::default();
        let mut sent = incoming(&[("p1", "https://api.example.com/v1")]);
        sent.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "bad".into(),
                url: "ftp://example.com/mcp".into(),
                api_key: String::new(),
            },
        );
        assert_eq!(
            merge_settings(&mut current, sent).unwrap_err().code,
            AppErrorCode::InvalidInput
        );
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
        assert!(
            p.name.is_empty()
                && p.base_url.is_empty()
                && p.api_key.is_empty()
                && p.model.is_empty()
        );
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

        for (secs, body) in [
            (1, "a"),
            (2, "b"),
            (3, "c"),
            (4, "d"),
            (5, "e"),
            (6, "f"),
            (7, "g"),
        ] {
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
        assert_eq!(
            std::fs::read_to_string(dir.join("settings-corrupt-x.json")).unwrap(),
            "keep"
        );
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
        assert!(
            normalize_mcp_server(&mut cfg).is_err(),
            "port 0 is not bindable"
        );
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

#[cfg(test)]
pub(crate) fn temp_test_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("xbrowser-{tag}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct MockSecretState {
    pub map: std::collections::HashMap<String, String>,
    pub set_history: Vec<(String, String)>,
    pub deleted: Vec<String>,
    pub fail_set_accounts: std::collections::HashSet<String>,
    pub fail_get_accounts: std::collections::HashSet<String>,
}

/// In-memory `SecretStore` with failure injection for unit tests (never
/// touches the real OS keyring).
#[cfg(test)]
pub(crate) struct MockSecretStore {
    pub state: parking_lot::Mutex<MockSecretState>,
}

#[cfg(test)]
impl MockSecretStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_pairs(pairs: &[(&str, &str)]) -> Self {
        let s = Self::new();
        {
            let mut st = s.state.lock();
            for (k, v) in pairs {
                st.map.insert((*k).to_string(), (*v).to_string());
            }
        }
        s
    }

    pub(crate) fn get(&self, account: &str) -> Option<String> {
        self.state.lock().map.get(account).cloned()
    }

    pub(crate) fn fail_set_for(&self, account: &str) {
        self.state
            .lock()
            .fail_set_accounts
            .insert(account.to_string());
    }

    /// Make reads of `account` fail with an error (as opposed to "no entry").
    pub(crate) fn fail_get_for(&self, account: &str) {
        self.state
            .lock()
            .fail_get_accounts
            .insert(account.to_string());
    }

    /// Let reads of `account` succeed again (a healed keyring).
    pub(crate) fn heal_get_for(&self, account: &str) {
        self.state.lock().fail_get_accounts.remove(account);
    }

    pub(crate) fn set_history(&self) -> Vec<(String, String)> {
        self.state.lock().set_history.clone()
    }

    pub(crate) fn contains_value(&self, value: &str) -> bool {
        self.state.lock().map.values().any(|v| v == value)
    }
}

#[cfg(test)]
impl Default for MockSecretStore {
    fn default() -> Self {
        Self {
            state: parking_lot::Mutex::new(MockSecretState::default()),
        }
    }
}

#[cfg(test)]
impl SecretStore for MockSecretStore {
    fn get_secret(&self, account: &str) -> Result<Option<String>, String> {
        let st = self.state.lock();
        if st.fail_get_accounts.contains(account) {
            return Err(format!("injected keyring read failure for {account}"));
        }
        Ok(st.map.get(account).cloned())
    }

    fn set_secret(&self, account: &str, value: &str) -> Result<(), String> {
        let mut st = self.state.lock();
        st.set_history
            .push((account.to_string(), value.to_string()));
        if st.fail_set_accounts.contains(account) {
            return Err(format!("injected keyring write failure for {account}"));
        }
        st.map.insert(account.to_string(), value.to_string());
        Ok(())
    }

    fn delete_secret(&self, account: &str) -> Result<(), String> {
        let mut st = self.state.lock();
        st.map.remove(account);
        st.deleted.push(account.to_string());
        Ok(())
    }
}

#[cfg(test)]
mod persistence_l15_tests {
    use super::*;
    use crate::error::AppErrorCode;

    fn provider_cfg(base_url: &str, key: &str) -> ProviderConfig {
        ProviderConfig {
            name: "p".into(),
            format: ApiFormat::Openai,
            base_url: base_url.into(),
            api_key: key.into(),
            model: "m".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    fn mcp_cfg(enabled: bool, token: &str, port: u16) -> McpServerSettings {
        McpServerSettings {
            enabled,
            host: "127.0.0.1".into(),
            port,
            api_key: token.into(),
            ..Default::default()
        }
    }

    fn vref(base: &str, plaintext: &str) -> String {
        format!(
            "{KEYRING_REF_PREFIX}{}",
            versioned_secret_account(base, plaintext)
        )
    }

    fn vacct(base: &str, plaintext: &str) -> String {
        versioned_secret_account(base, plaintext)
    }

    fn raw_disk_map(path: &Path) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_slice(&std::fs::read(path).expect("read main store file"))
            .expect("main store file is valid JSON object")
    }

    fn assert_no_tmp_left(dir: &Path) {
        let leftovers: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|e| e.file_name())
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    }

    #[test]
    fn atomic_replace_concurrent_writers_never_tear_and_leave_unique_tmp_cleaned() {
        let dir = temp_test_dir("atomic-concurrency");
        let path = dir.join(STORE_FILE);

        // Deterministic naming shape `<file>.<pid>.<seq>.tmp` and uniqueness.
        let t1 = tmp_path_for(&path, 1);
        let t2 = tmp_path_for(&path, 2);
        assert_ne!(t1, t2);
        assert!(t1
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("{STORE_FILE}.{}.", std::process::id())));
        assert!(t1.to_string_lossy().ends_with(".tmp"));

        let handles: Vec<_> = (0..8)
            .map(|worker| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..20 {
                        let marker = format!("w{worker}-r{round}");
                        let payload = serde_json::json!({
                            "marker": marker,
                            "pad": "x".repeat(4096),
                        });
                        let bytes = serde_json::to_vec_pretty(&payload).unwrap();
                        atomic_replace_bytes(&path, &bytes).expect("atomic replace succeeds");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let final_v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).expect("never torn JSON");
        assert_eq!(final_v["pad"].as_str().unwrap().len(), 4096);
        assert!(final_v["marker"].as_str().unwrap().starts_with('w'));
        assert_no_tmp_left(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_mutate_and_failed_disk_write_never_pollute_cache_mirror_or_disk() {
        let dir = temp_test_dir("tx-failure");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::with_pairs(&[("provider:p1", "sk-old-key")]);

        let mut current = Settings {
            active: Some("p1".into()),
            ..Settings::default()
        };
        current.providers.insert(
            "p1".into(),
            provider_cfg("https://api.openai.com/v1", "sk-old-key"),
        );
        commit_settings_transaction(
            &Settings::default(),
            &current,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .expect("initial commit");

        let main_before = std::fs::read(&path).unwrap();
        let cache_before = store.get(SETTINGS_KEY);

        // 1) Failing mutate closure: candidate dropped, cache/disk untouched.
        let err = run_store_transaction(store.as_ref(), |candidate| {
            candidate.insert("poison".into(), serde_json::json!("bad"));
            Err::<(), String>("closure rejected".into())
        })
        .unwrap_err();
        assert_eq!(err, "closure rejected");
        assert!(store.get("poison").is_none());
        assert_eq!(store.get(SETTINGS_KEY), cache_before);
        assert_eq!(std::fs::read(&path).unwrap(), main_before);

        // 2) Real atomic write failure: target path is a DIRECTORY, so
        // replacing `settings.json` fails at replace time AFTER tmp write.
        let dir_target = dir.join("blocked-target");
        std::fs::create_dir_all(&dir_target).unwrap();
        let blocked_store = AppStore::new(dir_target.clone(), store.snapshot_map());
        let mut next = current.clone();
        next.active = None;
        next.providers.insert(
            "p2".into(),
            provider_cfg("https://api.openai.com/v1", "sk-should-not-commit"),
        );
        let err = commit_settings_transaction(
            &current,
            &next,
            blocked_store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .expect_err("writing over a directory target must fail");
        assert!(!err.is_empty());
        // Mirror, store cache, and main file all kept old values.
        assert_eq!(mirror.0.lock().active.as_deref(), Some("p1"));
        assert!(!mirror.0.lock().providers.contains_key("p2"));
        assert_eq!(blocked_store.get(SETTINGS_KEY), cache_before);
        assert_eq!(std::fs::read(&path).unwrap(), main_before);
        assert_no_tmp_left(&dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_appstore_cache_llm_is_never_carried_into_settings_commit() {
        let dir = temp_test_dir("cache-dirty-llm");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let current = incoming_one("p1", "sk-real");
        commit_settings_transaction(
            &Settings::default(),
            &current,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();

        // Legacy `store.set` polluted cache["llm"] with garbage/plaintext
        // BEFORE any save. Our settings commit replaces `"llm"` wholesale
        // from `settings_to_disk(next)`, never from dirty cache.
        store.set(
            SETTINGS_KEY,
            serde_json::json!({"providers": {"evil": {"apiKey": "sk-dirty-pollution"}}}),
        );
        assert_eq!(
            store.get(SETTINGS_KEY).unwrap()["providers"]["evil"]["apiKey"],
            "sk-dirty-pollution"
        );

        let mut next = mirror.0.lock().clone();
        next.search_engine_url = Some("https://example.test/s?q={}".into());
        commit_settings_transaction(&current, &next, store.as_ref(), &mirror, &secrets, false)
            .unwrap();

        let disk_text = std::fs::read_to_string(&path).unwrap();
        assert!(!disk_text.contains("sk-dirty-pollution"));
        assert!(!disk_text.contains("evil"));
        assert_eq!(
            store.get(SETTINGS_KEY).unwrap(),
            raw_disk_map(&path)[SETTINGS_KEY]
        );
        assert!(mirror.0.lock().providers.contains_key("p1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn incoming_one(id: &str, key: &str) -> Settings {
        let mut s = Settings {
            active: Some(id.into()),
            ..Settings::default()
        };
        s.providers
            .insert(id.into(), provider_cfg("https://api.openai.com/v1", key));
        s
    }

    #[test]
    fn corrupt_main_recovers_from_valid_bak_and_quarantines_broken_file() {
        let dir = temp_test_dir("bak-recovery");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let v1 = incoming_one("p1", "sk-one");
        commit_settings_transaction(
            &Settings::default(),
            &v1,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        // Also persist a non-settings top-level key that must survive recovery.
        store
            .update_map(|m| {
                m.insert(
                    "bookmarks".into(),
                    serde_json::json!([{"url": "https://a.test", "title": "A"}]),
                );
                Ok(())
            })
            .unwrap();

        // Second settings commit: `.bak` is updated to the previous good main.
        let v2 = incoming_one("p2", "sk-two");
        commit_settings_transaction(&v1, &v2, store.as_ref(), &mirror, &secrets, false).unwrap();
        let bak_before = std::fs::read_to_string(bak_path_for(&path)).unwrap();
        assert!(
            !bak_before.contains("sk-one"),
            ".bak must never hold plaintext"
        );
        assert!(bak_before.contains("keyring:provider:p1"));

        // Corrupt main file (truncated mid-write).
        std::fs::write(&path, b"{\"llm\": {\"active\": \"p2\", \"providers\": {").unwrap();
        let outcome = prepare_store_path(&path);
        assert_eq!(outcome, StorePrepareOutcome::RestoredFromBackup);

        let recovered = raw_disk_map(&path);
        assert_eq!(
            recovered[SETTINGS_KEY]["active"], "p1",
            "restored from previous known-good .bak"
        );
        assert_eq!(
            recovered["bookmarks"][0]["title"], "A",
            "non-settings keys recovered too"
        );
        assert_eq!(
            corrupt_backups(&dir).len(),
            1,
            "corrupt main moved aside, not deleted"
        );

        // Corrupt file in .bak is ALSO replaced? .bak must still be valid JSON.
        assert!(is_valid_store_object(
            &std::fs::read(bak_path_for(&path)).unwrap()
        ));

        // R-030: Missing main is NOT auto-resurrected from .bak (explicit reset
        // works); load_raw likewise returns defaults when main file is absent.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(prepare_store_path(&path), StorePrepareOutcome::Missing);
        assert!(!path.exists());

        // Both main and .bak corrupt -> quarantine main, no bogus restore.
        std::fs::write(&path, b"not json").unwrap();
        std::fs::write(bak_path_for(&path), b"{broken").unwrap();
        assert_eq!(
            prepare_store_path(&path),
            StorePrepareOutcome::QuarantinedCorrupt
        );
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_migrates_to_keyring_refs_memory_real_and_baks_scrubbed() {
        let dir = temp_test_dir("l15-migrate");
        let path = dir.join(STORE_FILE);

        let mut legacy = Settings {
            active: Some("p1".into()),
            mcp_server: mcp_cfg(false, "local-mcp-token-999", 16699),
            ..Settings::default()
        };
        legacy.providers.insert(
            "p1".into(),
            provider_cfg("https://api.openai.com/v1", "sk-live-plaintext-1"),
        );
        legacy.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "search".into(),
                url: "https://mcp.example/mcp".into(),
                api_key: "remote-mcp-key-777".into(),
            },
        );
        let mut raw_map = serde_json::Map::new();
        raw_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&legacy).unwrap());
        raw_map.insert("bookmarks".into(), serde_json::json!([1, 2, 3]));
        let legacy_text = serde_json::to_string_pretty(&raw_map).unwrap();
        std::fs::write(&path, &legacy_text).unwrap();
        // Legacy `.bak` and old corrupt dumps also contain plaintext on disk.
        std::fs::write(bak_path_for(&path), &legacy_text).unwrap();
        std::fs::write(dir.join("settings-corrupt-100.json"), &legacy_text).unwrap();
        // Partially truncated corrupt dump with an apiKey inside.
        std::fs::write(
            dir.join("settings-corrupt-99.json"),
            "{\"llm\":{\"providers\":{\"p1\":{\"apiKey\":\"sk-truncated-xyz\"",
        )
        .unwrap();

        let secrets = MockSecretStore::new();
        let store = AppStore::open_at_path(path.clone());
        let loaded: Settings = serde_json::from_value(store.get(SETTINGS_KEY).unwrap()).unwrap();
        let (resolved, report) = resolve_and_migrate_secrets(loaded, &secrets);
        assert_eq!(report.migrated_plaintext, 3);
        assert!(report.failed_accounts.is_empty());
        assert_eq!(
            secrets.get("provider:p1").as_deref(),
            Some("sk-live-plaintext-1")
        );
        assert_eq!(
            secrets.get("mcp-client:m1").as_deref(),
            Some("remote-mcp-key-777")
        );
        assert_eq!(
            secrets.get("mcp-server:local").as_deref(),
            Some("local-mcp-token-999")
        );

        let mirror = SettingsState::new();
        commit_settings_transaction(
            &resolved,
            &resolved,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        assert!(
            sanitize_secret_backups_on_disk(&dir, &secrets) >= 1,
            "legacy plaintext .bak was rewritten with vault-backed refs"
        );

        // Main + `.bak` contain NO plaintext secrets, and `.bak` refs resolve.
        for p in [path.clone(), bak_path_for(&path)] {
            let text = std::fs::read_to_string(&p).unwrap();
            for secret in [
                "sk-live-plaintext-1",
                "remote-mcp-key-777",
                "local-mcp-token-999",
            ] {
                assert!(
                    !text.contains(secret),
                    "{text} in {} leaked {secret}",
                    p.display()
                );
            }
        }
        let bak_resolved = assert_bak_refs_resolve(&bak_path_for(&path), &secrets);
        assert_eq!(bak_resolved.providers["p1"].api_key, "sk-live-plaintext-1");

        // Quarantine `settings-corrupt-*.json` files are IMMUTABLE lossless
        // isolation: never blanked, never rewritten in place by sanitizer.
        assert_eq!(
            std::fs::read_to_string(dir.join("settings-corrupt-100.json")).unwrap(),
            legacy_text,
            "complete quarantined legacy file preserved byte-for-byte"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("settings-corrupt-99.json")).unwrap(),
            "{\"llm\":{\"providers\":{\"p1\":{\"apiKey\":\"sk-truncated-xyz\"",
            "truncated sole-copy snapshot never blanked to empty"
        );
        assert!(bak_path_for(&path).exists());

        let disk_map = raw_disk_map(&path);
        assert_eq!(
            disk_map[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            vref("provider:p1", "sk-live-plaintext-1")
        );
        assert_eq!(
            disk_map[SETTINGS_KEY]["mcpServers"]["m1"]["apiKey"],
            vref("mcp-client:m1", "remote-mcp-key-777")
        );
        assert_eq!(
            disk_map[SETTINGS_KEY]["mcpServer"]["apiKey"],
            vref("mcp-server:local", "local-mcp-token-999")
        );
        assert_eq!(disk_map["bookmarks"], serde_json::json!([1, 2, 3]));

        // Memory mirror keeps REAL values so LLM / MCP auth paths work unchanged.
        {
            let mem = mirror.0.lock();
            assert_eq!(mem.providers["p1"].api_key, "sk-live-plaintext-1");
            assert_eq!(mem.mcp_servers["m1"].api_key, "remote-mcp-key-777");
            assert_eq!(mem.mcp_server.api_key, "local-mcp-token-999");

            // get_settings scrubs provider & external MCP keys to sentinel — refs never leak to UI.
            let view = settings_view(&mem, &std::collections::BTreeSet::new());
            assert_eq!(view.providers["p1"].api_key, KEY_SENTINEL);
            assert_eq!(view.mcp_servers["m1"].api_key, KEY_SENTINEL);
            let providers_json = serde_json::to_string(&view.providers).unwrap();
            assert!(!providers_json.contains("keyring:"));
            assert!(!providers_json.contains("sk-live-plaintext-1"));
        }

        // Simulated next launch: resolve refs back to real keys from vault.
        let store2 = AppStore::open_at_path(path.clone());
        let loaded2: Settings = serde_json::from_value(store2.get(SETTINGS_KEY).unwrap()).unwrap();
        let (resolved2, report2) = resolve_and_migrate_secrets(loaded2, &secrets);
        assert_eq!(report2.migrated_plaintext, 0);
        assert_eq!(report2.resolved_refs, 3);
        assert_eq!(resolved2.providers["p1"].api_key, "sk-live-plaintext-1");
        assert_eq!(resolved2.mcp_servers["m1"].api_key, "remote-mcp-key-777");
        assert_eq!(resolved2.mcp_server.api_key, "local-mcp-token-999");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_keyring_failure_keeps_real_key_in_memory_and_leaves_file_for_retry() {
        let secrets = MockSecretStore::new();
        secrets.fail_set_for("provider:p1");
        let mut s = Settings::default();
        s.providers
            .insert("p1".into(), provider_cfg("https://a.test/v1", "sk-keep-me"));
        s.providers
            .insert("p2".into(), provider_cfg("https://b.test/v1", "sk-other"));

        let (resolved, report) = resolve_and_migrate_secrets(s.clone(), &secrets);
        assert_eq!(report.failed_accounts, vec!["provider:p1".to_string()]);
        assert_eq!(report.migrated_plaintext, 1, "p2 migrated fine");
        // Memory keeps the real key even for failed migration; file policy leaves disk untouched.
        assert_eq!(resolved.providers["p1"].api_key, "sk-keep-me");
        assert_eq!(resolved.providers["p2"].api_key, "sk-other");
    }

    /// Regression: after a FAILED startup migration the store cache still
    /// holds the plaintext the vault refused. The next unrelated transaction
    /// (a bookmark) scrubbed it into a `keyring:` reference that resolved to
    /// nothing on the following launch — every key the vault had refused was
    /// silently destroyed, with the `.bak` scrubbed the same way.
    #[test]
    fn failed_startup_migration_survives_unrelated_store_writes_until_retry() {
        let dir = temp_test_dir("l15-retry-migration");
        let path = dir.join(STORE_FILE);
        let mut legacy = Settings::default();
        legacy
            .providers
            .insert("p1".into(), provider_cfg("https://a.test/v1", "sk-keep-p1"));
        legacy
            .providers
            .insert("p2".into(), provider_cfg("https://b.test/v1", "sk-keep-p2"));
        let mut raw_map = serde_json::Map::new();
        raw_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&legacy).unwrap());
        std::fs::write(&path, serde_json::to_string_pretty(&raw_map).unwrap()).unwrap();

        // Launch 1: the vault refuses p1 (p2 migrates fine).
        let secrets = MockSecretStore::new();
        secrets.fail_set_for("provider:p1");
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let loaded: Settings = serde_json::from_value(store.get(SETTINGS_KEY).unwrap()).unwrap();
        assert!(!startup_secret_pass(
            store.as_ref(),
            &mirror,
            loaded,
            false,
            &secrets
        ));
        assert_eq!(secrets.get("provider:p2").as_deref(), Some("sk-keep-p2"));
        {
            let mem = mirror.0.lock();
            assert_eq!(mem.providers["p1"].api_key, "sk-keep-p1");
            assert_eq!(mem.providers["p2"].api_key, "sk-keep-p2");
        }

        // The user adds a bookmark: a transaction that does not touch `llm`.
        store
            .update_map(|m| {
                m.insert(
                    "bookmarks".into(),
                    serde_json::json!([{ "url": "https://x.test" }]),
                );
                Ok(())
            })
            .unwrap();
        let disk = raw_disk_map(&path);
        assert!(disk["bookmarks"].is_array());
        let disk_llm: Settings = serde_json::from_value(disk[SETTINGS_KEY].clone()).unwrap();
        assert_eq!(
            disk_llm.providers["p1"].api_key, "sk-keep-p1",
            "a key the vault refused must not become a reference to nothing"
        );
        // Non-llm bookmark write does NOT rotate `.bak` (issue 6 contract):
        // no `.bak` was rotated in with the failed-migration plaintext.
        assert!(
            !bak_path_for(&path).exists(),
            "non-llm write must not create/rotate .bak"
        );

        // Launch 2: the vault works again → the retry migrates both keys.
        let healed = MockSecretStore::with_pairs(&[("provider:p2", "sk-keep-p2")]);
        let store2 = AppStore::open_at_path(path.clone());
        let mirror2 = SettingsState::new();
        let loaded2: Settings = serde_json::from_value(store2.get(SETTINGS_KEY).unwrap()).unwrap();
        assert!(startup_secret_pass(
            store2.as_ref(),
            &mirror2,
            loaded2,
            false,
            &healed
        ));
        {
            let mem2 = mirror2.0.lock();
            assert_eq!(mem2.providers["p1"].api_key, "sk-keep-p1");
            assert_eq!(mem2.providers["p2"].api_key, "sk-keep-p2");
        }
        assert!(
            !store2.secret_scrub_held(),
            "scrubbing resumes once every key is in the vault"
        );
        let disk2 = raw_disk_map(&path);
        assert_eq!(
            disk2[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            vref("provider:p1", "sk-keep-p1")
        );
        assert_eq!(
            disk2[SETTINGS_KEY]["providers"]["p2"]["apiKey"],
            vref("provider:p2", "sk-keep-p2")
        );
        assert_eq!(
            disk2["bookmarks"],
            serde_json::json!([{ "url": "https://x.test" }])
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a reference the vault could not READ (an error, not "no
    /// entry") was cleared in memory and the cleared value persisted — at
    /// startup and by every later save — although the key was still in the
    /// vault. The reference must survive such a session untouched.
    #[test]
    fn unread_keyring_reference_is_kept_on_disk_for_the_next_launch() {
        let dir = temp_test_dir("l15-unread-ref");
        let path = dir.join(STORE_FILE);
        let mut on_disk = Settings::default();
        on_disk.providers.insert(
            "p1".into(),
            provider_cfg("https://a.test/v1", "keyring:provider:p1"),
        );
        on_disk.providers.insert(
            "p2".into(),
            provider_cfg("https://b.test/v1", "sk-plain-p2"),
        );
        let mut raw_map = serde_json::Map::new();
        raw_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&on_disk).unwrap());
        std::fs::write(&path, serde_json::to_string_pretty(&raw_map).unwrap()).unwrap();

        // Launch 1: the vault holds p1's key but cannot read it right now.
        let secrets = MockSecretStore::with_pairs(&[("provider:p1", "sk-vault-p1")]);
        secrets.fail_get_for("provider:p1");
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let loaded: Settings = serde_json::from_value(store.get(SETTINGS_KEY).unwrap()).unwrap();
        assert!(!startup_secret_pass(
            store.as_ref(),
            &mirror,
            loaded,
            false,
            &secrets
        ));
        // Memory never carries the reference string …
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "");
        // … and startup wrote nothing: the file is exactly as it was.
        let disk = raw_disk_map(&path);
        assert_eq!(
            disk[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            "keyring:provider:p1"
        );
        assert_eq!(
            disk[SETTINGS_KEY]["providers"]["p2"]["apiKey"],
            "sk-plain-p2"
        );

        // A settings save in that session must not turn the unread key into "".
        // (Bind the clone first: a guard temporary in the argument list would
        // live to the end of the statement and deadlock the commit's own lock.)
        let current = mirror.0.lock().clone();
        let mut next = current.clone();
        next.active = Some("p2".into());
        commit_settings_transaction(&current, &next, store.as_ref(), &mirror, &secrets, false)
            .unwrap();
        let disk = raw_disk_map(&path);
        assert_eq!(
            disk[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            "keyring:provider:p1"
        );
        assert_eq!(
            disk[SETTINGS_KEY]["providers"]["p2"]["apiKey"],
            vref("provider:p2", "sk-plain-p2")
        );
        assert_eq!(
            secrets.get("provider:p1").as_deref(),
            Some("sk-vault-p1"),
            "the vault entry is left alone"
        );

        // Launch 2: the keyring is readable again → the key comes back.
        secrets.heal_get_for("provider:p1");
        let store2 = AppStore::open_at_path(path.clone());
        let mirror2 = SettingsState::new();
        let loaded2: Settings = serde_json::from_value(store2.get(SETTINGS_KEY).unwrap()).unwrap();
        assert!(startup_secret_pass(
            store2.as_ref(),
            &mirror2,
            loaded2,
            false,
            &secrets
        ));
        {
            let mem2 = mirror2.0.lock();
            assert_eq!(mem2.providers["p1"].api_key, "sk-vault-p1");
            assert_eq!(mem2.providers["p2"].api_key, "sk-plain-p2");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sentinel_is_backfilled_and_never_enters_keyring_or_disk() {
        let dir = temp_test_dir("sentinel");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::with_pairs(&[("provider:p1", "sk-real-key")]);

        let mut current = incoming_one("p1", "sk-real-key");
        commit_settings_transaction(
            &Settings::default(),
            &current,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        assert!(secrets.set_history().iter().all(|(_, v)| v != KEY_SENTINEL));

        let mut incoming = incoming_one("p1", KEY_SENTINEL);
        incoming.mcp_servers.insert(
            "new-m".into(),
            McpServerConfig {
                name: "new".into(),
                url: "http://127.0.0.1:9/mcp".into(),
                api_key: KEY_SENTINEL.into(),
            },
        );
        let mut next = current.clone();
        merge_settings(&mut next, incoming).unwrap();
        // For a brand-new id with sentinel, merge resolves to empty — never sentinel.
        assert_eq!(next.mcp_servers["new-m"].api_key, "");
        assert_eq!(next.providers["p1"].api_key, "sk-real-key");

        let history_len = secrets.set_history().len();
        commit_settings_transaction(&current, &next, store.as_ref(), &mirror, &secrets, false)
            .unwrap();
        let new_history = &secrets.set_history()[history_len..];
        assert!(new_history
            .iter()
            .all(|(_, v)| v != KEY_SENTINEL && !v.starts_with(KEYRING_REF_PREFIX)));
        assert!(
            !secrets
                .set_history()
                .iter()
                .any(|(a, _)| a == "mcp-client:new-m"),
            "empty key never written to keyring"
        );
        current.active = next.active.clone();

        // Direct call guard: passing raw sentinel into sync is an error, writes nothing.
        let bad = Settings {
            providers: [(
                "bad".into(),
                provider_cfg("https://x.test/v1", KEY_SENTINEL),
            )]
            .into_iter()
            .collect(),
            ..Settings::default()
        };
        assert!(sync_secrets_to_keyring(&bad, &secrets, false).is_err());
        assert!(secrets.set_history().iter().all(|(_, v)| v != KEY_SENTINEL));

        // settings_to_disk of sentinel is empty string (never written to vault).
        assert_eq!(settings_to_disk(&bad).providers["bad"].api_key, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_clear_and_removed_provider_clean_keyring_only_after_commit() {
        let dir = temp_test_dir("clear-cleanup");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let mut current = incoming_one("p1", "sk-p1");
        current.providers.insert(
            "p2".into(),
            provider_cfg("https://api.openai.com/v1", "sk-p2"),
        );
        current.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1:8/mcp".into(),
                api_key: "tok-m1".into(),
            },
        );
        current.mcp_server = mcp_cfg(false, "local-token-xyz", 16699);
        commit_settings_transaction(
            &Settings::default(),
            &current,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        assert_eq!(
            secrets.get(&vacct("provider:p1", "sk-p1")).as_deref(),
            Some("sk-p1")
        );

        // Incoming keeps only p1 with EXPLICIT EMPTY (clear), removes p2 and m1,
        // and clears local MCP token (disabled server allows empty token).
        let mut sent = Settings {
            active: Some("p1".into()),
            ..Settings::default()
        };
        sent.providers
            .insert("p1".into(), provider_cfg("https://api.openai.com/v1", ""));
        sent.mcp_server = mcp_cfg(false, "", 16699);

        // First test against a FAILING disk writer: removals must NOT delete vault keys!
        let dir_target = dir.join("blocked-dir");
        std::fs::create_dir_all(&dir_target).unwrap();
        let blocked_store = AppStore::new(dir_target.clone(), store.snapshot_map());
        let mut failed_next = current.clone();
        merge_settings(&mut failed_next, sent.clone()).unwrap();
        assert!(commit_settings_transaction(
            &current,
            &failed_next,
            blocked_store.as_ref(),
            &mirror,
            &secrets,
            false
        )
        .is_err());
        assert_eq!(
            secrets.get(&vacct("provider:p2", "sk-p2")).as_deref(),
            Some("sk-p2"),
            "failed save must not delete vault keys"
        );
        assert_eq!(mirror.0.lock().providers.len(), 2);

        // Now succeed: p2 & m1 removed, p1 explicitly cleared. Main disk drops
        // those references immediately, but `.bak` now holds v1 (previous main)
        // and STILL references them (R-001): their vault entries are protected
        // for one backup generation so recovering from `.bak` never loses keys.
        let mut next = current.clone();
        merge_settings(&mut next, sent).unwrap();
        commit_settings_transaction(&current, &next, store.as_ref(), &mirror, &secrets, false)
            .unwrap();
        for (vac, plain) in [
            (vacct("provider:p1", "sk-p1"), "sk-p1"),
            (vacct("provider:p2", "sk-p2"), "sk-p2"),
            (vacct("mcp-client:m1", "tok-m1"), "tok-m1"),
            (
                vacct("mcp-server:local", "local-token-xyz"),
                "local-token-xyz",
            ),
        ] {
            assert_eq!(
                secrets.get(&vac).as_deref(),
                Some(plain),
                "still referenced by new .bak -> vault entry retained for backup recovery"
            );
        }
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "");
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            ""
        );

        // Next commit rotates `.bak` to v2 (which no longer references any of
        // them): once NEITHER main NOR `.bak` references them, GC deletes them.
        let cur3 = mirror.0.lock().clone();
        let mut v3 = cur3.clone();
        v3.search_engine_url = Some("https://gc-trigger.test/?q={}".into());
        commit_settings_transaction(&cur3, &v3, store.as_ref(), &mirror, &secrets, false).unwrap();
        for vac in [
            vacct("provider:p1", "sk-p1"),
            vacct("provider:p2", "sk-p2"),
            vacct("mcp-client:m1", "tok-m1"),
            vacct("mcp-server:local", "local-token-xyz"),
        ] {
            assert_eq!(
                secrets.get(&vac),
                None,
                "unreferenced by both main and rotated .bak -> cleaned after commit"
            );
        }
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyring_write_failure_on_new_key_aborts_save_without_disk_or_memory_change() {
        let dir = temp_test_dir("keyring-fail-abort");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let current = incoming_one("p1", "sk-existing");
        commit_settings_transaction(
            &Settings::default(),
            &current,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        let disk_before = std::fs::read(&path).unwrap();

        let mut next = current.clone();
        next.active = Some("p2".into());
        next.providers.insert(
            "p2".into(),
            provider_cfg("https://api.openai.com/v1", "sk-new-topsecret-999"),
        );
        secrets.fail_set_for(&vacct("provider:p2", "sk-new-topsecret-999"));

        let err =
            commit_settings_transaction(&current, &next, store.as_ref(), &mirror, &secrets, false)
                .expect_err("keyring write failure must abort runtime save");
        assert!(err.contains("钥匙串"));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            disk_before,
            "disk byte-for-byte unchanged"
        );
        assert_eq!(
            mirror.0.lock().active.as_deref(),
            Some("p1"),
            "memory unchanged"
        );
        assert!(!mirror.0.lock().providers.contains_key("p2"));
        assert_eq!(
            store.get(SETTINGS_KEY),
            current.get_llm_disk_value_for_test()
        );
        assert!(
            !secrets.contains_value("sk-new-topsecret-999"),
            "failed key never persisted in vault"
        );
        assert_no_tmp_left(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    trait TestDiskValue {
        fn get_llm_disk_value_for_test(&self) -> Option<serde_json::Value>;
    }
    impl TestDiskValue for Settings {
        fn get_llm_disk_value_for_test(&self) -> Option<serde_json::Value> {
            serde_json::to_value(settings_to_disk(self)).ok()
        }
    }

    #[test]
    fn compensation_rollback_restores_previous_everywhere_and_formats_error() {
        let dir = temp_test_dir("compensation");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let previous = Settings {
            active: Some("p1".into()),
            mcp_server: mcp_cfg(false, "", 16699),
            ..incoming_one("p1", "sk-before")
        };
        commit_settings_transaction(
            &Settings::default(),
            &previous,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();

        // Commit new settings that later fail runtime apply.
        let mut failed_new = previous.clone();
        failed_new.active = Some("p2".into());
        failed_new.providers.insert(
            "p2".into(),
            provider_cfg("https://api.openai.com/v1", "sk-after"),
        );
        commit_settings_transaction(
            &previous,
            &failed_new,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        assert_eq!(mirror.0.lock().active.as_deref(), Some("p2"));

        // Runtime apply failed -> compensating rollback commit of `previous`
        // with STRICT keyring errors (tolerate=false, H08).
        commit_settings_transaction(
            &failed_new,
            &previous,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .expect("rollback commit succeeds");
        assert_eq!(mirror.0.lock().active.as_deref(), Some("p1"));
        assert!(!mirror.0.lock().mcp_server.enabled);
        assert_eq!(raw_disk_map(&path)[SETTINGS_KEY]["active"], "p1");
        assert_eq!(
            store.get(SETTINGS_KEY).unwrap(),
            raw_disk_map(&path)[SETTINGS_KEY],
            "cache matches disk after rollback"
        );
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            vref("provider:p1", "sk-before")
        );
        assert_eq!(
            secrets.get(&vacct("provider:p1", "sk-before")).as_deref(),
            Some("sk-before")
        );
        // R-001: `.bak` was just refreshed to `failed_new` (v2), which still
        // references p2's `sk-after` — so the vault entry is retained so `.bak`
        // recovery can resolve p2's key.
        assert_eq!(
            secrets.get(&vacct("provider:p2", "sk-after")).as_deref(),
            Some("sk-after"),
            "p2 key still referenced by .bak after rollback -> kept"
        );
        // Once a later commit rotates `.bak` past `failed_new`, GC removes it.
        let mut later = mirror.0.lock().clone();
        later.search_engine_url = Some("https://rotate-bak.test/?q={}".into());
        commit_settings_transaction(&previous, &later, store.as_ref(), &mirror, &secrets, false)
            .unwrap();
        assert_eq!(
            secrets.get(&vacct("provider:p2", "sk-after")),
            None,
            "rolled-back provider's versioned entry cleaned once .bak no longer references it"
        );

        let apply_err = crate::error::AppError::new(AppErrorCode::InvalidInput, "端口被占用");
        let rolled = compensation_error(&apply_err, Ok(()), Ok(()));
        assert_eq!(rolled.code, AppErrorCode::InvalidInput);
        assert!(rolled.message.contains("已自动回滚"), "{}", rolled.message);
        assert!(!rolled.message.contains("配置已部分生效"));

        let partial = compensation_error(&apply_err, Err("disk full".into()), Ok(()));
        assert!(
            partial.message.contains("配置已部分生效"),
            "{}",
            partial.message
        );
        assert!(partial.message.contains("请重新加载设置"));
        assert!(partial.message.contains("disk full"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_bind_rejects_occupied_port_only_when_binding_new_endpoint() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();

        let before_off = mcp_cfg(false, "", port);
        let after_on = mcp_cfg(true, &"a".repeat(MIN_MCP_TOKEN_LEN), port);
        assert!(
            preflight_mcp_bind(&before_off, &after_on).is_err(),
            "enabling on an occupied port fails preflight"
        );

        // Same port already enabled (own listener scenario): skipped.
        let before_on = mcp_cfg(true, &"b".repeat(MIN_MCP_TOKEN_LEN), port);
        assert!(preflight_mcp_bind(&before_on, &after_on).is_ok());

        // Disabled after: never preflight.
        let after_off = mcp_cfg(false, "", port);
        assert!(preflight_mcp_bind(&before_off, &after_off).is_ok());
    }

    #[test]
    fn exposed_skills_dedupe_before_50_cap_slim_content_and_restart_semantics() {
        let mut list: Vec<McpExposedSkill> = Vec::new();
        for _ in 0..30 {
            list.push(McpExposedSkill {
                id: " dup-id ".into(),
                name: "first".into(),
                description: String::new(),
                content: "old".into(),
            });
        }
        for bad in ["../evil", "a b", "含中文"] {
            list.push(McpExposedSkill {
                id: bad.into(),
                name: "bad".into(),
                description: String::new(),
                content: "c".into(),
            });
        }
        list.push(McpExposedSkill {
            id: "x".repeat(129),
            name: "long".into(),
            description: String::new(),
            content: "c".into(),
        });
        for i in 0..60 {
            list.push(McpExposedSkill {
                id: format!("skill-{i}"),
                name: format!("n{i}"),
                description: format!("d{i}"),
                content: format!("body-{i}"),
            });
        }

        let current_exposed = vec![McpExposedSkill {
            id: "dup-id".into(),
            name: "prev".into(),
            description: "prev-d".into(),
            content: "legacy-prev-body".into(),
        }];
        let library = vec![crate::storage::skill_library::SkillLibraryItem {
            id: "dup-id".into(),
            name: "库最新名".into(),
            description: "库最新描述".into(),
            content: "库实时正文（不进 settings）".into(),
            source: String::new(),
            ts: 1,
        }];

        // Case A: library NOT initialized -> dedup/cap to 50, content backfilled
        // for empty incoming item from current snapshot by id, never re-adding
        // unchecked ids.
        let mut uninit_list = list.clone();
        uninit_list.push(McpExposedSkill {
            id: "only-in-prev".into(),
            name: "prev-only".into(),
            description: String::new(),
            content: "x".into(),
        });
        let mut prev = current_exposed.clone();
        prev.push(McpExposedSkill {
            id: "unchecked".into(),
            name: "u".into(),
            description: String::new(),
            content: "should-not-be-added".into(),
        });
        // Make `dup-id` incoming content empty so fallback backfills it.
        for item in &mut uninit_list {
            if item.id.trim() == "dup-id" {
                item.content.clear();
            }
        }
        normalize_exposed_skills_for_save(&mut uninit_list, false, &library, &prev);
        assert_eq!(uninit_list.len(), MAX_EXPOSED_SKILLS);
        let ids: std::collections::HashSet<_> = uninit_list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids.len(), uninit_list.len(), "no duplicate ids");
        assert_eq!(uninit_list[0].id, "dup-id", "first occurrence order kept");
        assert_eq!(
            uninit_list[0].content, "legacy-prev-body",
            "pre-init backfilled old content"
        );
        assert!(
            !ids.contains("unchecked"),
            "unchecked id never re-added from current"
        );
        assert!(uninit_list
            .iter()
            .all(|s| crate::storage::skill_library::is_valid_skill_id(&s.id)));

        // Case B: library initialized -> content ALWAYS cleared to "" even
        // when library/front-end had content, metadata refreshed from library.
        let mut init_list = list.clone();
        normalize_exposed_skills_for_save(&mut init_list, true, &library, &prev);
        assert_eq!(init_list.len(), MAX_EXPOSED_SKILLS);
        assert!(
            init_list.iter().all(|s| s.content.is_empty()),
            "initialized library never stores content"
        );
        assert_eq!(init_list[0].name, "库最新名");
        assert_eq!(init_list[0].description, "库最新描述");

        // Even non-initialized commit of init_list clears on disk when we slim
        // via settings_view too.
        let mut mcp = mcp_cfg(false, "", 16699);
        mcp.exposed_skills = init_list.clone();
        let s = Settings {
            mcp_server: mcp,
            ..Settings::default()
        };
        let view = settings_view(&s, &std::collections::BTreeSet::new());
        assert!(view
            .mcp_server
            .exposed_skills
            .iter()
            .all(|x| x.content.is_empty()));
        assert!(
            serde_json::to_value(&view.mcp_server).unwrap()["exposedSkills"][0]
                .as_object()
                .unwrap()
                .contains_key("content"),
            "content field still present on wire (empty string), wire contract intact"
        );

        // content-only change does NOT require restart; id/name/desc change DOES.
        let a = vec![McpExposedSkill {
            id: "s1".into(),
            name: "A".into(),
            description: "d".into(),
            content: "old".into(),
        }];
        let mut b = a.clone();
        b[0].content = "brand new body".into();
        assert!(
            !exposed_skills_needs_restart(&a, &b),
            "content-only edits never restart listener"
        );
        b[0].name = "B".into();
        assert!(
            exposed_skills_needs_restart(&a, &b),
            "metadata/selection changes restart listener"
        );
    }

    #[test]
    fn text_redaction_handles_escapes_truncation_and_keeps_refs() {
        let text = r#"{"providers":{"a":{"apiKey":"sk-\"escaped\"-secret"},"b":{"apiKey":"keyring:provider:b"},"c":{"apiKey":""},"d":{"apiKey":"••••••"},"m":{"api_key":"snake-secret"}}}"#;
        let red = redact_secret_fields_in_text(text);
        assert!(!red.contains("escaped"));
        assert!(!red.contains("snake-secret"));
        assert!(red.contains("keyring:provider:b"), "refs preserved");
        assert!(red.contains("••••••"));
        let parsed: serde_json::Value =
            serde_json::from_str(&red).expect("redacted text still valid JSON");
        assert_eq!(parsed["providers"]["a"]["apiKey"], "");

        let truncated = "{\"llm\":{\"apiKey\":\"sk-half-written";
        let red2 = redact_secret_fields_in_text(truncated);
        assert!(
            !red2.contains("sk-half-written"),
            "truncated string secret also removed: {red2}"
        );
        // Non-secret text without apiKey fields is byte-identical.
        assert_eq!(
            redact_secret_fields_in_text("plain body 中文 {}"),
            "plain body 中文 {}"
        );
    }

    #[test]
    fn versioned_secret_accounts_are_deterministic_fnv1a_and_value_specific() {
        assert_eq!(fnv1a64(b""), 0xcbf29ce484222325);
        assert_eq!(fnv1a64(b"a"), 0xaf63dc4c8601ec8c);
        let a = versioned_secret_account("provider:p1", "secret-value");
        assert_eq!(a, versioned_secret_account("provider:p1", "secret-value"));
        assert_ne!(a, versioned_secret_account("provider:p1", "other-value"));
        assert_ne!(a, versioned_secret_account("provider:p2", "secret-value"));
        let hash_part = a.strip_prefix("provider:p1-").expect("base prefix kept");
        assert_eq!(hash_part.len(), 16);
        assert!(hash_part.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn h08_partial_keyring_failure_never_overwrites_committed_secret_or_disk() {
        let dir = temp_test_dir("h08-partial-vault-fail");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let mut current = incoming_one("p1", "sk-old-p1");
        current.providers.insert(
            "p2".into(),
            provider_cfg("https://api.openai.com/v1", "sk-old-p2"),
        );
        commit_settings_transaction(
            &Settings::default(),
            &current,
            &store,
            &mirror,
            &secrets,
            false,
        )
        .unwrap();

        let disk_before = std::fs::read(&path).unwrap();
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            vref("provider:p1", "sk-old-p1")
        );

        let mut next = current.clone();
        next.active = Some("p2".into());
        next.providers.get_mut("p1").unwrap().api_key = "sk-new-p1".into();
        next.providers.get_mut("p2").unwrap().api_key = "sk-new-p2".into();
        // p1 sorts BEFORE p2: p1's NEW versioned entry gets written first, then
        // p2's vault write fails — p1's OLD vault entry must be untouched.
        secrets.fail_set_for(&vacct("provider:p2", "sk-new-p2"));
        assert!(
            commit_settings_transaction(&current, &next, &store, &mirror, &secrets, false).is_err()
        );

        assert_eq!(std::fs::read(&path).unwrap(), disk_before);
        assert_eq!(
            secrets.get(&vacct("provider:p1", "sk-old-p1")).as_deref(),
            Some("sk-old-p1"),
            "old committed vault value was not overwritten"
        );
        // Simulate a fresh launch resolving the on-disk references.
        let loaded_from_disk: Settings =
            serde_json::from_value(raw_disk_map(&path)[SETTINGS_KEY].clone()).unwrap();
        let (resolved_disk, report) = resolve_and_migrate_secrets(loaded_from_disk, &secrets);
        assert!(report.unread_accounts.is_empty());
        assert_eq!(resolved_disk.providers["p1"].api_key, "sk-old-p1");
        assert_eq!(resolved_disk.providers["p2"].api_key, "sk-old-p2");
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "sk-old-p1");

        // Once vault heals, the same save succeeds and moves refs atomically.
        secrets.state.lock().fail_set_accounts.clear();
        commit_settings_transaction(&current, &next, &store, &mirror, &secrets, false).unwrap();
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            vref("provider:p1", "sk-new-p1")
        );
        // R-001: old p1/p2 entries are still referenced by the new `.bak`
        // (previous main) right after commit, so they stay alive; once a later
        // commit moves `.bak` past them they are cleaned up.
        assert_eq!(
            secrets.get(&vacct("provider:p1", "sk-old-p1")).as_deref(),
            Some("sk-old-p1"),
            "old entry still referenced by .bak is protected"
        );
        let loaded2: Settings =
            serde_json::from_value(raw_disk_map(&path)[SETTINGS_KEY].clone()).unwrap();
        let (resolved2, _) = resolve_and_migrate_secrets(loaded2, &secrets);
        assert_eq!(resolved2.providers["p1"].api_key, "sk-new-p1");
        assert_eq!(resolved2.providers["p2"].api_key, "sk-new-p2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h08_disk_failure_after_vault_sync_keeps_old_entry_and_old_resolution() {
        let dir = temp_test_dir("h08-disk-fail");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let current = incoming_one("p1", "old-disk-safe-key");
        commit_settings_transaction(
            &Settings::default(),
            &current,
            &store,
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        let main_before = std::fs::read(&path).unwrap();

        let dir_target = dir.join("blocked-dir-target");
        std::fs::create_dir_all(&dir_target).unwrap();
        let blocked_store = AppStore::new(dir_target, store.snapshot_map());
        let mut next = current.clone();
        next.providers.get_mut("p1").unwrap().api_key = "brand-new-rejected-key".into();
        assert!(commit_settings_transaction(
            &current,
            &next,
            &blocked_store,
            &mirror,
            &secrets,
            false
        )
        .is_err());

        assert_eq!(std::fs::read(&path).unwrap(), main_before);
        assert_eq!(
            secrets
                .get(&vacct("provider:p1", "old-disk-safe-key"))
                .as_deref(),
            Some("old-disk-safe-key")
        );
        let loaded: Settings =
            serde_json::from_value(raw_disk_map(&path)[SETTINGS_KEY].clone()).unwrap();
        let (resolved, _) = resolve_and_migrate_secrets(loaded, &secrets);
        assert_eq!(resolved.providers["p1"].api_key, "old-disk-safe-key");
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "old-disk-safe-key");
        assert_no_tmp_left(&dir);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h08_rollback_is_strict_and_scoped_to_unsuperseded_mcp_field() {
        let dir = temp_test_dir("h08-strict-rollback");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let previous = incoming_one("p1", "sk-rollback-old");
        commit_settings_transaction(
            &Settings::default(),
            &previous,
            &store,
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        let mut failed_new = previous.clone();
        failed_new.providers.get_mut("p1").unwrap().api_key = "sk-rollback-failed-new".into();
        commit_settings_transaction(&previous, &failed_new, &store, &mirror, &secrets, false)
            .unwrap();
        // R-001: the new `.bak` (previous main) still references the old entry,
        // so forward cleanup KEEPS it alive for backup recovery.
        let old_vacct = vacct("provider:p1", "sk-rollback-old");
        assert_eq!(secrets.get(&old_vacct).as_deref(), Some("sk-rollback-old"));
        // Drop it from the mock vault explicitly (simulating external keyring
        // loss) to exercise H08's rollback re-create + strict write-failure path.
        secrets.delete_secret(&old_vacct).unwrap();
        assert_eq!(secrets.get(&old_vacct), None);
        let disk_before_rb = std::fs::read(&path).unwrap();
        secrets.fail_set_for(&old_vacct);
        assert!(
            commit_settings_transaction(&failed_new, &previous, &store, &mirror, &secrets, false)
                .is_err(),
            "strict rollback must propagate vault write failure"
        );
        assert_eq!(std::fs::read(&path).unwrap(), disk_before_rb);

        secrets.state.lock().fail_set_accounts.remove(&old_vacct);
        commit_settings_transaction(&failed_new, &previous, &store, &mirror, &secrets, false)
            .unwrap();
        let loaded: Settings =
            serde_json::from_value(raw_disk_map(&path)[SETTINGS_KEY].clone()).unwrap();
        let (resolved, _) = resolve_and_migrate_secrets(loaded, &secrets);
        assert_eq!(resolved.providers["p1"].api_key, "sk-rollback-old");

        // Scoped rollback merge: concurrent non-MCP edits survive; a newer
        // mcp_server edit supersedes and skips rollback entirely.
        let prev_mcp = mcp_cfg(false, "old-local-token-1234567890123456", 16699);
        let committed_mcp = mcp_cfg(true, "new-local-token-1234567890123456", 17777);
        let mut current_now = failed_new.clone();
        current_now.mcp_server = committed_mcp.clone();
        current_now.active = Some("p1".into());
        current_now.search_engine_url = Some("https://concurrent.test/s?q={}".into());
        current_now.providers.insert(
            "concurrent-p".into(),
            provider_cfg("https://api.openai.com/v1", "sk-concurrent"),
        );
        let target = scoped_rollback_target(&current_now, &prev_mcp, &committed_mcp)
            .expect("unchanged committed mcp rolls back");
        assert!(mcp_server_eq(&target.mcp_server, &prev_mcp));
        assert!(target.providers.contains_key("concurrent-p"));
        assert_eq!(
            target.search_engine_url.as_deref(),
            Some("https://concurrent.test/s?q={}")
        );

        let mut moved_on = current_now.clone();
        moved_on.mcp_server.port = 18888;
        assert!(scoped_rollback_target(&moved_on, &prev_mcp, &committed_mcp).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m41_unread_versioned_and_legacy_refs_keep_clear_replace_and_remove() {
        let dir = temp_test_dir("m41-unread-lifecycle");
        let path = dir.join(STORE_FILE);
        let p1_saved_acct = vacct("provider:p1", "vault-p1-secret");
        let m1_saved_acct = vacct("mcp-client:m1", "mcp-secret-val");

        let mut on_disk = Settings {
            active: Some("p1".into()),
            ..Settings::default()
        };
        on_disk.providers.insert(
            "p1".into(),
            provider_cfg(
                "https://a.test/v1",
                &format!("{KEYRING_REF_PREFIX}{p1_saved_acct}"),
            ),
        );
        on_disk.providers.insert(
            "p2".into(),
            provider_cfg("https://a.test/v1", "keyring:provider:p2"),
        );
        on_disk.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1:8/mcp".into(),
                api_key: format!("{KEYRING_REF_PREFIX}{m1_saved_acct}"),
            },
        );
        let mut raw_map = serde_json::Map::new();
        raw_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&on_disk).unwrap());
        raw_map.insert("bookmarks".into(), serde_json::json!([{"id": "b1"}]));
        std::fs::write(&path, serde_json::to_string_pretty(&raw_map).unwrap()).unwrap();

        let secrets = MockSecretStore::with_pairs(&[
            (p1_saved_acct.as_str(), "vault-p1-secret"),
            ("provider:p2", "legacy-p2-secret"),
            (m1_saved_acct.as_str(), "mcp-secret-val"),
        ]);
        for acct in [
            p1_saved_acct.as_str(),
            "provider:p2",
            m1_saved_acct.as_str(),
        ] {
            secrets.fail_get_for(acct);
        }
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let loaded: Settings = serde_json::from_value(store.get(SETTINGS_KEY).unwrap()).unwrap();
        assert!(!startup_secret_pass(
            store.as_ref(),
            &mirror,
            loaded,
            false,
            &secrets
        ));
        {
            let mem = mirror.0.lock();
            assert_eq!(mem.providers["p1"].api_key, "");
            assert_eq!(mem.providers["p2"].api_key, "");
            assert_eq!(mem.mcp_servers["m1"].api_key, "");
            let view = settings_view(&mem, &mirror.unread_secret_accounts());
            assert_eq!(view.providers["p1"].api_key, KEY_SENTINEL);
            assert_eq!(view.providers["p2"].api_key, KEY_SENTINEL);
            assert_eq!(view.mcp_servers["m1"].api_key, KEY_SENTINEL);
        }

        // 1) UI roundtrip with KEY_SENTINEL for all three: exact saved refs
        // (versioned AND legacy) survive byte-for-byte and vault is untouched.
        let current = mirror.0.lock().clone();
        let mut sent_keep = current.clone();
        sent_keep.providers.get_mut("p1").unwrap().api_key = KEY_SENTINEL.into();
        sent_keep.providers.get_mut("p2").unwrap().api_key = KEY_SENTINEL.into();
        sent_keep.mcp_servers.get_mut("m1").unwrap().api_key = KEY_SENTINEL.into();
        sent_keep.search_engine_url = Some("https://keep.test/?q={}".into());
        assert!(
            explicit_unread_clears(&current, &sent_keep, &mirror.unread_secret_refs()).is_empty()
        );
        let mut next_keep = current.clone();
        merge_settings(&mut next_keep, sent_keep).unwrap();
        commit_settings_transaction(&current, &next_keep, &store, &mirror, &secrets, false)
            .unwrap();
        let disk_keep = raw_disk_map(&path)[SETTINGS_KEY].clone();
        assert_eq!(
            disk_keep["providers"]["p1"]["apiKey"],
            format!("{KEYRING_REF_PREFIX}{p1_saved_acct}")
        );
        assert_eq!(
            disk_keep["providers"]["p2"]["apiKey"],
            "keyring:provider:p2"
        );
        assert_eq!(
            disk_keep["mcpServers"]["m1"]["apiKey"],
            format!("{KEYRING_REF_PREFIX}{m1_saved_acct}")
        );
        assert_eq!(
            secrets.get(&p1_saved_acct).as_deref(),
            Some("vault-p1-secret")
        );
        assert_eq!(mirror.unread_secret_accounts().len(), 3);

        // 2) Explicit clear of unread p1: sentinel vs "" distinguished; failed
        // disk write keeps unread + vault entry; success removes ref & vault.
        let cur2 = mirror.0.lock().clone();
        let mut sent_clear_p1 = cur2.clone();
        sent_clear_p1
            .providers
            .get_mut("p1")
            .unwrap()
            .api_key
            .clear();
        sent_clear_p1.providers.get_mut("p2").unwrap().api_key = KEY_SENTINEL.into();
        sent_clear_p1.mcp_servers.get_mut("m1").unwrap().api_key = KEY_SENTINEL.into();
        let clears1 = explicit_unread_clears(&cur2, &sent_clear_p1, &mirror.unread_secret_refs());
        let expected_clears: std::collections::BTreeSet<String> =
            ["provider:p1".to_string()].into_iter().collect();
        assert_eq!(clears1, expected_clears);
        let mut next_clear_p1 = cur2.clone();
        merge_settings(&mut next_clear_p1, sent_clear_p1).unwrap();
        commit_settings_transaction_with_clears(
            &cur2,
            &next_clear_p1,
            &store,
            &mirror,
            &secrets,
            false,
            &clears1,
        )
        .unwrap();
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p1"]["apiKey"],
            ""
        );
        // R-001: main no longer references p1 and unread state is cleared, but
        // the new `.bak` (step-1 main) still references `p1_saved_acct`, so its
        // vault entry is retained for backup recovery (cleaned once `.bak` moves on).
        assert_eq!(
            secrets.get(&p1_saved_acct).as_deref(),
            Some("vault-p1-secret"),
            "cleared unread vault entry retained while .bak still references it"
        );
        assert!(!mirror.unread_secret_accounts().contains("provider:p1"));
        assert_eq!(
            settings_view(&mirror.0.lock(), &mirror.unread_secret_accounts()).providers["p1"]
                .api_key,
            "",
            "cleared key view is now empty, not sentinel"
        );
        assert_eq!(
            raw_disk_map(&path)["bookmarks"],
            serde_json::json!([{"id": "b1"}]),
            "unrelated store keys preserved"
        );

        // 3) Failed write for p2 clear: original ref and unread state survive.
        let cur3 = mirror.0.lock().clone();
        let mut sent_clear_p2 = cur3.clone();
        sent_clear_p2
            .providers
            .get_mut("p2")
            .unwrap()
            .api_key
            .clear();
        sent_clear_p2
            .providers
            .get_mut("p1")
            .unwrap()
            .api_key
            .clear();
        sent_clear_p2.mcp_servers.get_mut("m1").unwrap().api_key = KEY_SENTINEL.into();
        let clears_p2 = explicit_unread_clears(&cur3, &sent_clear_p2, &mirror.unread_secret_refs());
        assert!(clears_p2.contains("provider:p2"));
        let mut next_clear_p2 = cur3.clone();
        merge_settings(&mut next_clear_p2, sent_clear_p2).unwrap();
        let blocked_dir = dir.join("m41-blocked-store");
        std::fs::create_dir_all(&blocked_dir).unwrap();
        let blocked = AppStore::new(blocked_dir, store.snapshot_map());
        assert!(commit_settings_transaction_with_clears(
            &cur3,
            &next_clear_p2,
            &blocked,
            &mirror,
            &secrets,
            false,
            &clears_p2
        )
        .is_err());
        assert!(mirror.unread_secret_accounts().contains("provider:p2"));
        assert_eq!(
            secrets.get("provider:p2").as_deref(),
            Some("legacy-p2-secret")
        );
        assert_eq!(
            raw_disk_map(&path)[SETTINGS_KEY]["providers"]["p2"]["apiKey"],
            "keyring:provider:p2"
        );

        // 4) Enter a NEW plaintext key on unread p2: becomes normal readable
        // key, old unread vault account removed after commit.
        let cur4 = mirror.0.lock().clone();
        let mut sent_replace = cur4.clone();
        sent_replace.providers.get_mut("p2").unwrap().api_key = "sk-new-p2-key".into();
        sent_replace.mcp_servers.get_mut("m1").unwrap().api_key = KEY_SENTINEL.into();
        let clears_replace =
            explicit_unread_clears(&cur4, &sent_replace, &mirror.unread_secret_refs());
        assert!(clears_replace.is_empty());
        let mut next_replace = cur4.clone();
        merge_settings(&mut next_replace, sent_replace).unwrap();
        commit_settings_transaction_with_clears(
            &cur4,
            &next_replace,
            &store,
            &mirror,
            &secrets,
            false,
            &clears_replace,
        )
        .unwrap();
        // Step 4's `.bak` is step-2 main (still `keyring:provider:p2`), so the
        // legacy p2 account is still protected by `.bak` for one more commit.
        assert_eq!(
            secrets.get("provider:p2").as_deref(),
            Some("legacy-p2-secret"),
            "superseded unread ref still referenced by .bak -> retained"
        );
        assert!(!mirror.unread_secret_accounts().contains("provider:p2"));
        assert_eq!(mirror.0.lock().providers["p2"].api_key, "sk-new-p2-key");

        // 5) Remove unread MCP server m1 from map: unread state cleared in memory;
        // vault entries still referenced by `.bak` stay protected until `.bak` rotates.
        let cur5 = mirror.0.lock().clone();
        let mut sent_remove = cur5.clone();
        sent_remove.mcp_servers.remove("m1");
        let clears_remove =
            explicit_unread_clears(&cur5, &sent_remove, &mirror.unread_secret_refs());
        assert!(clears_remove.contains("mcp-client:m1"));
        let mut next_remove = cur5.clone();
        merge_settings(&mut next_remove, sent_remove).unwrap();
        commit_settings_transaction_with_clears(
            &cur5,
            &next_remove,
            &store,
            &mirror,
            &secrets,
            false,
            &clears_remove,
        )
        .unwrap();
        assert!(mirror.unread_secret_accounts().is_empty());
        assert!(raw_disk_map(&path)[SETTINGS_KEY]["mcpServers"]
            .as_object()
            .unwrap()
            .is_empty());

        // 6) One more non-secret commit rotates `.bak` to step-5 main (which
        // references neither p1_saved_acct, legacy provider:p2 nor m1_saved_acct):
        // now all three unreferenced vault entries are cleaned.
        let cur6 = mirror.0.lock().clone();
        let mut next6 = cur6.clone();
        next6.search_engine_url = Some("https://final-gc.test/?q={}".into());
        commit_settings_transaction(&cur6, &next6, &store, &mirror, &secrets, false).unwrap();
        assert_eq!(secrets.get(&p1_saved_acct), None);
        assert_eq!(secrets.get("provider:p2"), None);
        assert_eq!(secrets.get(&m1_saved_acct), None);

        // Next launch resolves cleanly with no dangling refs.
        let final_disk: Settings =
            serde_json::from_value(raw_disk_map(&path)[SETTINGS_KEY].clone()).unwrap();
        let (final_resolved, final_report) = resolve_and_migrate_secrets(final_disk, &secrets);
        assert!(final_report.unread_accounts.is_empty());
        assert_eq!(final_resolved.providers["p2"].api_key, "sk-new-p2-key");
        assert_eq!(final_resolved.providers["p1"].api_key, "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l13_merge_rejects_bad_ids_case_collisions_and_missing_active() {
        let incoming_local = |pairs: &[(&str, &str)]| {
            let mut s = Settings::default();
            for (id, url) in pairs {
                s.providers.insert((*id).to_string(), provider_cfg(url, ""));
            }
            s
        };
        let mut current = incoming_one("existing", "sk-existing");

        for bad_key in ["", " p1", "p1 ", "p1\nx", "p1\0x"] {
            let mut sent = incoming_local(&[(bad_key, "https://api.openai.com/v1")]);
            sent.active = None;
            let err = merge_settings(&mut current, sent).unwrap_err();
            assert_eq!(err.code, AppErrorCode::InvalidInput, "{bad_key:?}");
        }

        // Case-insensitive duplicate ids in providers and MCP servers.
        let case_dup = incoming_local(&[
            ("P1", "https://api.openai.com/v1"),
            ("p1", "https://api.openai.com/v1"),
        ]);
        assert_eq!(
            merge_settings(&mut current, case_dup).unwrap_err().code,
            AppErrorCode::InvalidInput
        );
        let mut mcp_dup = Settings::default();
        for id in ["Search", "search"] {
            mcp_dup.mcp_servers.insert(
                id.into(),
                McpServerConfig {
                    name: id.into(),
                    url: "http://127.0.0.1:9/mcp".into(),
                    api_key: String::new(),
                },
            );
        }
        assert_eq!(
            merge_settings(&mut current, mcp_dup).unwrap_err().code,
            AppErrorCode::InvalidInput
        );

        // Active must name a provider present in the merged map.
        let mut missing_active = incoming_local(&[("p1", "https://api.openai.com/v1")]);
        missing_active.active = Some("gone".into());
        assert_eq!(
            merge_settings(&mut current, missing_active)
                .unwrap_err()
                .code,
            AppErrorCode::InvalidInput
        );
        let mut wrong_case_active = incoming_local(&[("p1", "https://api.openai.com/v1")]);
        wrong_case_active.active = Some("P1".into());
        assert!(merge_settings(&mut current, wrong_case_active).is_err());

        // Unchanged after every rejection; valid exact active works.
        assert!(current.providers.contains_key("existing"));
        assert!(!current.providers.contains_key("p1"));
        let mut valid = incoming_local(&[("p1", "https://api.openai.com/v1")]);
        valid.active = Some("p1".into());
        merge_settings(&mut current, valid).unwrap();
        assert_eq!(current.active.as_deref(), Some("p1"));
        assert!(!current.providers.contains_key("existing"));
    }

    // --- R-001: .bak refs & vault-before-ref GC lifecycle -----------------------

    fn assert_bak_refs_resolve(bak_file: &Path, secrets: &dyn SecretStore) -> Settings {
        let bak_text = std::fs::read_to_string(bak_file).expect("read .bak");
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&bak_text).expect("parse .bak map");
        let bak_llm = map[SETTINGS_KEY].clone();
        let bak_settings: Settings = serde_json::from_value(bak_llm).expect("parse .bak Settings");
        let (resolved, report) = resolve_and_migrate_secrets(bak_settings, secrets);
        assert!(
            report.unread_accounts.is_empty() && report.failed_accounts.is_empty(),
            "every .bak ref must be readable from vault: {:?}",
            report.unread_accounts
        );
        let mut refs = std::collections::BTreeSet::new();
        collect_refs_from_llm_json(&map[SETTINGS_KEY], &mut refs);
        for r in refs {
            assert!(
                secrets.get_secret(&r).ok().flatten().is_some(),
                ".bak reference keyring:{r} must exist in vault (no dangling refs)"
            );
        }
        resolved
    }

    #[test]
    fn r001_rotation_keeps_old_secret_while_bak_references_it_then_gc_collects() {
        let dir = temp_test_dir("r001-rotate");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();
        let bak_file = bak_path_for(&path);

        // v1(A): initial commit.
        let v1 = incoming_one("p1", "sk-key-A");
        commit_settings_transaction(
            &Settings::default(),
            &v1,
            store.as_ref(),
            &mirror,
            &secrets,
            false,
        )
        .unwrap();
        let vacct_a = vacct("provider:p1", "sk-key-A");
        let vacct_b = vacct("provider:p1", "sk-key-B");

        // v2(B): rotate key A -> B.
        let mut v2 = mirror.0.lock().clone();
        v2.providers.get_mut("p1").unwrap().api_key = "sk-key-B".into();
        commit_settings_transaction(&v1, &v2, store.as_ref(), &mirror, &secrets, false).unwrap();

        assert_eq!(
            secrets.get(&vacct_a).as_deref(),
            Some("sk-key-A"),
            "A must NOT be deleted while .bak still references A"
        );
        assert_eq!(secrets.get(&vacct_b).as_deref(), Some("sk-key-B"));
        // Recovering from `.bak` right now yields v1 with working key A!
        let recovered = assert_bak_refs_resolve(&bak_file, &secrets);
        assert_eq!(recovered.providers["p1"].api_key, "sk-key-A");

        // v3(B unchanged, other field edit): `.bak` becomes v2 (refs B only),
        // so A is no longer referenced by main OR `.bak` and gets GC'd.
        let v3_base = mirror.0.lock().clone();
        let mut v3 = v3_base.clone();
        v3.search_engine_url = Some("https://gc.test/s?q={}".into());
        commit_settings_transaction(&v3_base, &v3, store.as_ref(), &mirror, &secrets, false)
            .unwrap();
        assert_eq!(
            secrets.get(&vacct_a),
            None,
            "A cleaned once neither main nor .bak references it"
        );
        assert_eq!(secrets.get(&vacct_b).as_deref(), Some("sk-key-B"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r001_sanitize_plaintext_bak_writes_vault_first_and_recovers_plaintext_a() {
        let dir = temp_test_dir("r001-sanitize-bak");
        let path = dir.join(STORE_FILE);
        let bak_file = bak_path_for(&path);
        let secrets = MockSecretStore::new();

        // Historical `.bak` holds plaintext A for p1 (and snake_case api_key on
        // p_snake) that vault has NEVER seen; main has unrelated settings.
        let bak_llm = serde_json::json!({
            "active": "p1",
            "providers": {
                "p1": { "name": "p", "baseUrl": "https://a.test/v1", "apiKey": "sk-plaintext-A" },
                "p_snake": { "name": "s", "baseUrl": "https://s.test/v1", "api_key": "sk-snake-in-bak" }
            },
            "mcpServers": {
                "m1": { "name": "m", "url": "https://m.test/mcp", "apiKey": "tok-plaintext-M1" }
            }
        });
        let mut bak_map = serde_json::Map::new();
        bak_map.insert(SETTINGS_KEY.into(), bak_llm);
        std::fs::write(&bak_file, serde_json::to_vec_pretty(&bak_map).unwrap()).unwrap();
        std::fs::write(&path, br#"{"llm":{"active":null,"providers":{}}}"#).unwrap();

        // Failure case first: vault refuses writing A -> .bak must NOT get a
        // dangling `keyring:` ref for A (plaintext kept rather than lost).
        secrets.fail_set_for(&vacct("provider:p1", "sk-plaintext-A"));
        assert!(sanitize_secret_backups_on_disk(&dir, &secrets) >= 1);
        let after_fail = std::fs::read_to_string(&bak_file).unwrap();
        assert!(
            after_fail.contains("sk-plaintext-A"),
            "failed vault write leaves plaintext A instead of dangling ref: {after_fail}"
        );
        assert!(
            secrets
                .get(&vacct("provider:p1", "sk-plaintext-A"))
                .is_none(),
            "vault never received A"
        );
        // m1 (not failed) WAS written to vault before replacing with its ref.
        assert_eq!(
            secrets
                .get(&vacct("mcp-client:m1", "tok-plaintext-M1"))
                .as_deref(),
            Some("tok-plaintext-M1")
        );

        // Vault heals -> second sanitize writes A into versioned vault account
        // and replaces A with its ref. Now `.bak` recovers A without plaintext.
        secrets.state.lock().fail_set_accounts.clear();
        sanitize_secret_backups_on_disk(&dir, &secrets);
        let healed_bak_text = std::fs::read_to_string(&bak_file).unwrap();
        assert!(
            !healed_bak_text.contains("sk-plaintext-A"),
            "{healed_bak_text}"
        );
        assert!(
            !healed_bak_text.contains("tok-plaintext-M1"),
            "{healed_bak_text}"
        );
        assert!(
            !healed_bak_text.contains("sk-snake-in-bak"),
            "{healed_bak_text}"
        );
        assert_eq!(
            secrets
                .get(&vacct("provider:p1", "sk-plaintext-A"))
                .as_deref(),
            Some("sk-plaintext-A")
        );
        assert_eq!(
            secrets
                .get(&vacct("provider:p_snake", "sk-snake-in-bak"))
                .as_deref(),
            Some("sk-snake-in-bak"),
            "snake_case api_key plaintext also written to vault before ref"
        );

        // Simulate main corrupt -> prepare_store_path restores .bak -> load_raw
        // + secret resolution recovers plaintext A from vault!
        std::fs::write(&path, b"{corrupt-main").unwrap();
        assert_eq!(
            prepare_store_path(&path),
            StorePrepareOutcome::RestoredFromBackup
        );
        let store = AppStore::open_at_path(path.clone());
        let (loaded, _) = load_raw(&store);
        let (resolved, report) = resolve_and_migrate_secrets(loaded, &secrets);
        assert!(report.unread_accounts.is_empty());
        assert_eq!(resolved.providers["p1"].api_key, "sk-plaintext-A");
        assert_eq!(resolved.mcp_servers["m1"].api_key, "tok-plaintext-M1");

        // Dangling Ok(None) semantics in resolve_and_migrate_secrets are intact:
        // a reference the vault truly does not have still clears to "" (not error).
        let dangling = Settings {
            providers: [(
                "gone".into(),
                provider_cfg("https://x.test/v1", "keyring:provider:gone-vacct"),
            )]
            .into_iter()
            .collect(),
            ..Settings::default()
        };
        let (d_resolved, d_report) = resolve_and_migrate_secrets(dangling, &secrets);
        assert_eq!(d_resolved.providers["gone"].api_key, "");
        assert!(d_report.unread_accounts.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- R-027: setters heal load_failed mirror before building `next` ----------

    #[test]
    fn r027_setters_after_load_failed_heal_preserve_providers_mcp_and_active() {
        let dir = temp_test_dir("r027-heal-setters");
        let path = dir.join(STORE_FILE);

        // Persist a rich original config via normal settings commit so vault
        // holds versioned secrets and disk holds keyring refs.
        let mut original = incoming_one("p1", "sk-p1-real");
        original.active = Some("p1".into());
        original
            .providers
            .insert("p2".into(), provider_cfg("https://b.test/v1", "sk-p2-real"));
        original.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "search".into(),
                url: "https://mcp.test/mcp".into(),
                api_key: "tok-m1-real".into(),
            },
        );
        original.mcp_server = mcp_cfg(false, "local-token-1234567890", 16699);
        original.workspace_dir = Some("D:/old-workspace".into());
        let seed_secrets = MockSecretStore::new();
        let seed_store = AppStore::open_at_path(path.clone());
        let seed_mirror = SettingsState::new();
        commit_settings_transaction(
            &Settings::default(),
            &original,
            &seed_store,
            &seed_mirror,
            &seed_secrets,
            false,
        )
        .unwrap();
        drop(seed_store);

        // 1) set_workspace_dir_inner on a store with failed initial load and
        // an EMPTY default mirror: heals mirror first -> preserves everything.
        let store1 = AppStore::new_with_load_state(path.clone(), serde_json::Map::new(), true);
        let mirror1 = SettingsState::new();
        assert!(store1.is_load_failed() && store1.settings_mirror_stale());
        set_workspace_dir_inner(&store1, &mirror1, &seed_secrets, "D:/new-workspace".into())
            .unwrap();
        {
            let m = mirror1.0.lock();
            assert_eq!(m.active.as_deref(), Some("p1"));
            assert_eq!(m.providers.len(), 2);
            assert_eq!(m.providers["p1"].api_key, "sk-p1-real");
            assert_eq!(m.mcp_servers["m1"].api_key, "tok-m1-real");
            assert_eq!(m.mcp_server.api_key, "local-token-1234567890");
            assert_eq!(m.workspace_dir.as_deref(), Some("D:/new-workspace"));
        }

        // 2) set_active_provider_inner on another fresh load_failed store:
        // switches active to p2 without losing p1/mcp/providers on disk.
        let store2 = AppStore::new_with_load_state(path.clone(), serde_json::Map::new(), true);
        let mirror2 = SettingsState::new();
        assert!(
            set_active_provider_inner(&store2, &mirror2, &seed_secrets, "p2").unwrap(),
            "active changed"
        );
        // Also no-op branch on stale store must still heal mirror, not return
        // Ok(false) while mirror is empty.
        assert!(!set_active_provider_inner(&store2, &mirror2, &seed_secrets, "p2").unwrap());

        // 3) set_mcp_server_settings_inner with sentinel token on a fresh
        // load_failed store: local token backfilled from HEALED mirror, and
        // providers / mcp_servers / active survive on disk + fresh read.
        let store3 = AppStore::new_with_load_state(path.clone(), serde_json::Map::new(), true);
        let mirror3 = SettingsState::new();
        let mut mcp_in = mcp_cfg(false, KEY_SENTINEL, 17777);
        mcp_in.host = "127.0.0.1".into();
        set_mcp_server_settings_inner(&store3, &mirror3, &seed_secrets, mcp_in, &[], false)
            .unwrap();

        let fresh_store = AppStore::open_at_path(path.clone());
        let (disk_raw, from_bak) = load_raw(&fresh_store);
        assert!(!from_bak);
        let (disk_s, _) = resolve_and_migrate_secrets(disk_raw, &seed_secrets);
        assert_eq!(disk_s.active.as_deref(), Some("p2"));
        assert_eq!(disk_s.providers.len(), 2);
        assert_eq!(disk_s.providers["p1"].api_key, "sk-p1-real");
        assert_eq!(disk_s.providers["p2"].api_key, "sk-p2-real");
        assert_eq!(disk_s.mcp_servers["m1"].api_key, "tok-m1-real");
        assert_eq!(disk_s.mcp_server.port, 17777);
        assert_eq!(disk_s.mcp_server.api_key, "local-token-1234567890");
        assert_eq!(disk_s.workspace_dir.as_deref(), Some("D:/new-workspace"));

        // 4) Unreadable disk + default stale mirror: setters REFUSE and never
        // overwrite disk with defaults.
        let bad_path = dir.join("still-broken.json");
        std::fs::write(&bad_path, b"{unparseable-json").unwrap();
        let bad_store =
            AppStore::new_with_load_state(bad_path.clone(), serde_json::Map::new(), true);
        let bad_mirror = SettingsState::new();
        assert!(set_workspace_dir_inner(
            &bad_store,
            &bad_mirror,
            &seed_secrets,
            "D:/should-not-land".into()
        )
        .is_err());
        assert!(set_active_provider_inner(&bad_store, &bad_mirror, &seed_secrets, "p1").is_err());
        assert_eq!(
            std::fs::read(&bad_path).unwrap(),
            b"{unparseable-json".to_vec(),
            "refused setter left unreadable file byte-for-byte untouched"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- R-029: scrub covers api_key and never writes dangling refs --------------

    #[test]
    fn r029_scrub_handles_snake_case_api_key_and_writes_only_vault_backed_refs() {
        let mut llm = serde_json::json!({
            "providers": {
                "p1": { "name": "a", "baseUrl": "https://a.test/v1", "api_key": "sk-snake-p1" },
                "p2": { "apiKey": "sk-camel-p2", "api_key": "tok-both" },
                "p3": { "apiKey": "keyring:provider:p3-existing", "api_key": KEY_SENTINEL },
                "p4": { "api_key": "" }
            },
            "mcpServers": {
                "m1": { "apiKey": "tok-camel-m1" },
                "m2": { "api_key": "tok-snake-m2" }
            },
            "mcpServer": { "api_key": "local-snake-token" },
            "mcp_servers": {
                "m3": { "apiKey": "tok-snake-container" }
            },
            "mcp_server": { "apiKey": "local-snake-container-token" }
        });
        scrub_llm_value_refs(&mut llm);

        assert_eq!(
            llm["providers"]["p1"]["api_key"],
            serde_json::json!(vref("provider:p1", "sk-snake-p1"))
        );
        assert_eq!(
            llm["providers"]["p2"]["apiKey"],
            serde_json::json!(vref("provider:p2", "sk-camel-p2"))
        );
        assert_eq!(
            llm["providers"]["p2"]["api_key"],
            serde_json::json!(vref("provider:p2", "tok-both"))
        );
        assert_eq!(
            llm["providers"]["p3"]["apiKey"],
            serde_json::json!("keyring:provider:p3-existing")
        );
        assert_eq!(llm["providers"]["p3"]["api_key"], serde_json::json!(""));
        assert_eq!(llm["providers"]["p4"]["api_key"], serde_json::json!(""));
        assert_eq!(
            llm["mcpServers"]["m2"]["api_key"],
            serde_json::json!(vref("mcp-client:m2", "tok-snake-m2"))
        );
        assert_eq!(
            llm["mcpServer"]["api_key"],
            serde_json::json!(vref("mcp-server:local", "local-snake-token"))
        );
        assert_eq!(
            llm["mcp_servers"]["m3"]["apiKey"],
            serde_json::json!(vref("mcp-client:m3", "tok-snake-container"))
        );
        assert_eq!(
            llm["mcp_server"]["apiKey"],
            serde_json::json!(vref("mcp-server:local", "local-snake-container-token"))
        );
        // Non-secret fields preserved; no plaintext remains anywhere.
        assert_eq!(
            llm["providers"]["p1"]["baseUrl"],
            serde_json::json!("https://a.test/v1")
        );
        for secret in [
            "sk-snake-p1",
            "sk-camel-p2",
            "tok-both",
            "tok-camel-m1",
            "tok-snake-m2",
            "local-snake-token",
            "tok-snake-container",
            "local-snake-container-token",
        ] {
            assert!(!llm.to_string().contains(secret), "plaintext {secret} left");
        }

        // The plaintext detector used to guard AppStore scrubbing must cover
        // the same snake_case shapes the scrubber rewrites.
        let mut raw_map = serde_json::Map::new();
        raw_map.insert(
            SETTINGS_KEY.into(),
            serde_json::json!({ "mcp_servers": { "m3": { "api_key": "tok-snake-m3" } } }),
        );
        assert!(llm_value_has_plaintext_secret(&raw_map));
        let mut ref_map = serde_json::Map::new();
        ref_map.insert(
            SETTINGS_KEY.into(),
            serde_json::json!({ "mcp_servers": { "m3": { "api_key": vref("mcp-client:m3", "x") } } }),
        );
        assert!(!llm_value_has_plaintext_secret(&ref_map));

        // Vault-backed scrub (`.bak` sanitizer path) guarantees EVERY ref it
        // writes exists in the vault — zero dangling refs.
        let secrets = MockSecretStore::new();
        let mut with_plain = serde_json::json!({
            "providers": { "p1": { "api_key": "sk-vault-backed-p1" } },
            "mcpServers": { "m1": { "api_key": "tok-vault-backed-m1" } }
        });
        scrub_llm_value_refs_with_vault(&mut with_plain, &secrets);
        let mut refs = std::collections::BTreeSet::new();
        collect_refs_from_llm_json(&with_plain, &mut refs);
        assert!(refs.len() >= 2);
        for r in refs {
            assert!(secrets.get(&r).is_some(), "ref keyring:{r} exists in vault");
        }
    }

    // --- R-030 / R-031: load_raw missing-main vs corrupt-llm and .bak backup -----

    fn disk_settings_with_p1(key: &str) -> Settings {
        incoming_one("p1", key)
    }

    #[test]
    fn r030_missing_main_resets_to_default_even_when_bak_exists() {
        let dir = temp_test_dir("r030-missing-main");
        let path = dir.join(STORE_FILE);
        let bak_s = disk_settings_with_p1("keyring:provider:p1-bak-ref");
        let mut bak_map = serde_json::Map::new();
        bak_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&bak_s).unwrap());
        bak_map.insert(
            "bookmarks".into(),
            serde_json::json!([{"title": "from-bak"}]),
        );
        let write_old_bak = |path: &Path| {
            std::fs::write(
                bak_path_for(path),
                serde_json::to_vec_pretty(&bak_map).unwrap(),
            )
            .unwrap();
        };
        write_old_bak(&path);

        // 1) User deletes settings.json -> startup writes full default main
        // (with default llm) AND neutralizes old `.bak` -> later bookmark write
        // -> reopen NEVER resurrects old provider / key.
        assert_eq!(prepare_store_path(&path), StorePrepareOutcome::Missing);
        let store = AppStore::open_at_path(path.clone());
        assert!(!store.is_load_failed());
        let secrets = MockSecretStore::new();
        let mirror = SettingsState::new();
        let (ok, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok);
        assert!(path.exists(), "startup persists full default main on reset");
        let disk_after_reset = raw_disk_map(&path);
        assert!(disk_after_reset.get(SETTINGS_KEY).is_some());
        assert!(disk_after_reset[SETTINGS_KEY]["providers"]
            .as_object()
            .unwrap()
            .is_empty());
        // Old `.bak` no longer carries the old provider.
        assert!(!std::fs::read_to_string(bak_path_for(&path))
            .unwrap()
            .contains("p1-bak-ref"));

        // Non-llm bookmark write must not drop llm or revive `.bak`.
        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([{"title": "new-bm"}]));
                Ok(())
            })
            .unwrap();
        let reopened = AppStore::open_at_path(path.clone());
        let (loaded_after_bm, from_bak_after_bm) = load_raw(&reopened);
        assert!(!from_bak_after_bm);
        assert!(loaded_after_bm.providers.is_empty());
        assert!(loaded_after_bm.active.is_none());

        // Pure decision helper: missing main OR missing `llm` never uses `.bak`.
        assert!(matches!(
            decide_load_raw(false, None, Some(bak_s.clone())),
            LoadRawDecision::Default { corrupt_main: None }
        ));
        assert!(matches!(
            decide_load_raw(true, None, Some(bak_s.clone())),
            LoadRawDecision::Default { corrupt_main: None }
        ));

        // 2) Existing valid JSON main without `llm` -> default llm persisted,
        // bookmarks preserved, old `.bak` providers never resurrected.
        write_old_bak(&path);
        std::fs::write(&path, b"{\"bookmarks\":[{\"title\":\"local\"}]}").unwrap();
        assert_eq!(prepare_store_path(&path), StorePrepareOutcome::Healthy);
        let store_existing = AppStore::open_at_path(path.clone());
        let mirror_existing = SettingsState::new();
        let (ok2, _) =
            sync_settings_mirror_from_store(&store_existing, &mirror_existing, &secrets);
        assert!(ok2);
        let (loaded_existing, from_bak_existing) = load_raw(&store_existing);
        assert!(!from_bak_existing);
        assert!(loaded_existing.providers.is_empty());
        assert_eq!(
            raw_disk_map(&path)["bookmarks"],
            serde_json::json!([{"title": "local"}]),
            "non-llm keys on existing main preserved when backfilling default llm"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r031_corrupt_llm_is_backed_up_before_adopting_bak_and_quarantined_when_no_bak() {
        // Case 1: main exists, llm fails Settings parse, usable `.bak` exists.
        let dir = temp_test_dir("r031-bak-backup");
        let path = dir.join(STORE_FILE);
        let bak_s = disk_settings_with_p1("keyring:provider:p1-good");
        let mut bak_map = serde_json::Map::new();
        bak_map.insert(SETTINGS_KEY.into(), serde_json::to_value(&bak_s).unwrap());
        std::fs::write(
            bak_path_for(&path),
            serde_json::to_vec_pretty(&bak_map).unwrap(),
        )
        .unwrap();

        let main_with_bad_llm = serde_json::json!({
            "llm": { "providers": "not-a-map", "apiKey": "sk-corrupt-secret-999" },
            "bookmarks": [{"title": "keep-me"}]
        });
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&main_with_bad_llm).unwrap(),
        )
        .unwrap();
        assert_eq!(prepare_store_path(&path), StorePrepareOutcome::Healthy);
        let store = AppStore::open_at_path(path.clone());
        let (loaded, from_bak) = load_raw(&store);
        assert!(from_bak, "adopted llm from .bak");
        assert_eq!(loaded.providers["p1"].api_key, "keyring:provider:p1-good");

        let snaps = corrupt_backups(&dir);
        assert_eq!(
            snaps.len(),
            1,
            "corrupt llm snapshotted even though .bak recovery succeeded: {snaps:?}"
        );
        let snap_text = std::fs::read_to_string(&snaps[0].1).unwrap();
        assert!(snap_text.contains("not-a-map"), "{snap_text}");
        assert!(
            snap_text.contains("sk-corrupt-secret-999"),
            "corrupt snapshot is LOSSLESS — never blank sole-copy plaintext: {snap_text}"
        );
        // Main file on disk untouched by load_raw (caller decides commit).
        assert_eq!(
            raw_disk_map(&path)["bookmarks"][0]["title"],
            serde_json::json!("keep-me")
        );

        // Case 2: corrupt llm and NO usable `.bak` -> still backed up, default returned.
        let dir2 = temp_test_dir("r031-default-backup");
        let path2 = dir2.join(STORE_FILE);
        std::fs::write(
            &path2,
            serde_json::to_vec_pretty(&main_with_bad_llm).unwrap(),
        )
        .unwrap();
        assert_eq!(prepare_store_path(&path2), StorePrepareOutcome::Healthy);
        let store2 = AppStore::open_at_path(path2);
        let (loaded2, from_bak2) = load_raw(&store2);
        assert!(!from_bak2);
        assert!(loaded2.providers.is_empty());
        let snaps2 = corrupt_backups(&dir2);
        assert_eq!(snaps2.len(), 1);
        let snap2 = std::fs::read_to_string(&snaps2[0].1).unwrap();
        assert!(snap2.contains("not-a-map"));
        assert!(snap2.contains("sk-corrupt-secret-999"));

        // Case 3: main file itself is unparseable JSON and `.bak` is valid ->
        // prepare_store_path restores `.bak` into main and load_raw reads main.
        std::fs::write(&path, b"{\"llm\": truncated").unwrap();
        assert_eq!(
            prepare_store_path(&path),
            StorePrepareOutcome::RestoredFromBackup
        );
        let store3 = AppStore::open_at_path(path);
        let (loaded3, from_bak3) = load_raw(&store3);
        assert!(!from_bak3);
        assert_eq!(loaded3.providers["p1"].api_key, "keyring:provider:p1-good");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}

#[cfg(test)]
mod review_20261227_fix_tests {
    use super::*;
    use crate::error::AppErrorCode;

    fn p_cfg(url: &str, key: &str) -> ProviderConfig {
        ProviderConfig {
            name: "p".into(),
            format: ApiFormat::Openai,
            base_url: url.into(),
            api_key: key.into(),
            model: "model-x".into(),
            max_rounds: 0,
            max_output_tokens: 0,
            context_length: 0,
            request_timeout: 0,
            multimodal: false,
            thinking: ThinkingMode::Auto,
        }
    }

    fn vacct(base: &str, plain: &str) -> String {
        versioned_secret_account(base, plain)
    }

    fn vref(base: &str, plain: &str) -> String {
        format!("{KEYRING_REF_PREFIX}{}", vacct(base, plain))
    }

    // 1) snake_case api_key / mcp_servers / mcp_server aliases are scrubbed AND
    // deserialized, migrated to vault refs, and survive non-llm writes/reopen.
    #[test]
    fn snake_case_and_camel_case_secrets_survive_full_startup_and_reopen() {
        let dir = temp_test_dir("alias-e2e");
        let path = dir.join(STORE_FILE);
        let mixed_llm = serde_json::json!({
            "active": "p1",
            "providers": {
                "p1": { "name": "p1", "baseUrl": "https://a.test/v1", "api_key": "sk-snake-p1", "model": "model-x" },
                "p2": { "name": "p2", "baseUrl": "https://b.test/v1", "apiKey": "sk-camel-p2", "model": "model-x" }
            },
            "mcp_servers": {
                "m_snake": { "name": "ms", "url": "http://127.0.0.1:9001/mcp", "api_key": "tok-snake-m" }
            },
            "mcpServers": {
                "m_camel": { "name": "mc", "url": "http://127.0.0.1:9002/mcp", "apiKey": "tok-camel-m" }
            },
            "mcp_server": { "enabled": false, "host": "127.0.0.1", "port": 16699, "api_key": "local-snake-tok" }
        });
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "llm": mixed_llm,
                "bookmarks": [{"title": "keep"}]
            }))
            .unwrap(),
        )
        .unwrap();

        // Direct serde aliases also work (scrub set subset of deserializable set).
        let direct: Settings = serde_json::from_value(serde_json::json!({
            "providers": { "p1": { "baseUrl": "https://a.test/v1", "api_key": "k" } },
            "mcp_servers": { "m1": { "url": "http://x.test/mcp", "api_key": "t" } },
            "mcp_server": { "api_key": "lt" }
        }))
        .unwrap();
        assert_eq!(direct.providers["p1"].api_key, "k");
        assert_eq!(direct.mcp_servers["m1"].api_key, "t");
        assert_eq!(direct.mcp_server.api_key, "lt");

        let secrets = MockSecretStore::new();
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let (ok, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok, "mixed snake/camel secrets must migrate cleanly");
        {
            let m = mirror.0.lock();
            assert_eq!(m.providers["p1"].api_key, "sk-snake-p1");
            assert_eq!(m.providers["p2"].api_key, "sk-camel-p2");
            assert_eq!(m.mcp_servers["m_snake"].api_key, "tok-snake-m");
            assert_eq!(m.mcp_servers["m_camel"].api_key, "tok-camel-m");
            assert_eq!(m.mcp_server.api_key, "local-snake-tok");
        }

        // Main file only has parseable vault refs (canonical camelCase).
        let disk_text = std::fs::read_to_string(&path).unwrap();
        for s in ["sk-snake-p1", "sk-camel-p2", "tok-snake-m", "tok-camel-m", "local-snake-tok"] {
            assert!(!disk_text.contains(s), "plaintext {s} left on disk: {disk_text}");
        }
        let main_map = raw_disk_map_for_test(&path);
        let main_llm = main_map.get(SETTINGS_KEY).unwrap();
        let main_s = parse_llm_settings(main_llm).expect("main llm parses as Settings");
        assert_eq!(main_s.providers["p1"].api_key, vref("provider:p1", "sk-snake-p1"));
        assert_eq!(main_s.providers["p2"].api_key, vref("provider:p2", "sk-camel-p2"));
        assert_eq!(main_s.mcp_servers["m_snake"].api_key, vref("mcp-client:m_snake", "tok-snake-m"));
        assert_eq!(main_s.mcp_servers["m_camel"].api_key, vref("mcp-client:m_camel", "tok-camel-m"));
        assert_eq!(main_s.mcp_server.api_key, vref("mcp-server:local", "local-snake-tok"));
        let (resolved_main, rep_main) = resolve_and_migrate_secrets(main_s.clone(), &secrets);
        assert!(rep_main.unread_accounts.is_empty());
        assert_eq!(resolved_main.providers["p1"].api_key, "sk-snake-p1");
        assert_eq!(resolved_main.mcp_server.api_key, "local-snake-tok");

        // Non-llm store write then reopen -> both keys still resolve.
        store
            .update_map(|m| {
                m.insert("linkage_enabled".into(), serde_json::json!(true));
                Ok(())
            })
            .unwrap();
        let reopened = AppStore::open_at_path(path.clone());
        let (loaded2, from_bak2) = load_raw(&reopened);
        assert!(!from_bak2);
        let (resolved2, rep2) = resolve_and_migrate_secrets(loaded2, &secrets);
        assert!(rep2.failed_accounts.is_empty() && rep2.unread_accounts.is_empty());
        assert_eq!(resolved2.providers["p1"].api_key, "sk-snake-p1");
        assert_eq!(resolved2.providers["p2"].api_key, "sk-camel-p2");
        assert_eq!(reopened.get("linkage_enabled"), Some(serde_json::json!(true)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn raw_disk_map_for_test(path: &Path) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    // 2) Truncated main with sole-copy key + `.bak` = `{}` -> quarantine keeps
    // original bytes (or vault-verified ref), never `""`; sanitizer never touches it.
    #[test]
    fn truncated_sole_copy_quarantine_is_never_blanked_or_modified() {
        let dir = temp_test_dir("sole-copy-quarantine");
        let path = dir.join(STORE_FILE);
        std::fs::write(&path, "{\"llm\":{\"providers\":{\"p1\":{\"apiKey\":\"sk-only-copy\"").unwrap();
        std::fs::write(bak_path_for(&path), b"{}").unwrap();

        let outcome = prepare_store_path(&path);
        // `.bak` = `{}` is a usable default-settings backup: prepare moves the
        // corrupt main losslessly aside FIRST, then restores `.bak` to main.
        assert_eq!(outcome, StorePrepareOutcome::RestoredFromBackup);
        let snaps = corrupt_backups(&dir);
        assert_eq!(snaps.len(), 1, "one lossless quarantine snapshot");
        let before_sanitize = std::fs::read(&snaps[0].1).unwrap();
        assert!(String::from_utf8_lossy(&before_sanitize).contains("sk-only-copy"));

        let secrets = MockSecretStore::new();
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let (ok, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok);

        // Quarantine file byte-identical after startup sanitizer + secret pass.
        let after_sanitize = std::fs::read(&snaps[0].1).unwrap();
        assert_eq!(before_sanitize, after_sanitize, "quarantine file immutable");
        assert!(String::from_utf8_lossy(&after_sanitize).contains("sk-only-copy"));
        assert!(!String::from_utf8_lossy(&after_sanitize).contains("\"apiKey\":\"\""));

        // Lossless `backup_corrupt_value` path also never writes `""` for plaintext.
        let v: serde_json::Value = serde_json::json!({
            "providers": { "p9": { "apiKey": "sk-only-copy-2", "maxRounds": -1 } }
        });
        backup_corrupt_value(&path, &v, "maxRounds negative");
        let found_second = corrupt_backups(&dir).iter().any(|(_, p)| {
            std::fs::read_to_string(p)
                .is_ok_and(|t| t.contains("sk-only-copy-2") && !t.contains("\"apiKey\":\"\""))
        });
        assert!(found_second, "backup_corrupt_value snapshot retains plaintext");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3) Bad maxRounds + plaintext sk-main-only in main + good `.bak` -> startup
    // preserves good `.bak`, migrates sk-main-only to verified vault, survives
    // bookmark write and later main corruption + reload.
    #[test]
    fn bad_llm_bak_recovery_preserves_bak_and_migrates_main_only_key() {
        let dir = temp_test_dir("from-bak-preserve");
        let path = dir.join(STORE_FILE);
        let bak = bak_path_for(&path);

        // Good `.bak` referencing vault-held key for p_good.
        let good_plain = "sk-good-bak-key";
        let good_vacct = vacct("provider:p_good", good_plain);
        let secrets = MockSecretStore::with_pairs(&[(good_vacct.as_str(), good_plain)]);
        let mut bak_llm = Settings {
            active: Some("p_good".into()),
            ..Settings::default()
        };
        bak_llm.providers.insert(
            "p_good".into(),
            p_cfg("https://good.test/v1", &format!("{KEYRING_REF_PREFIX}{good_vacct}")),
        );
        std::fs::write(
            &bak,
            serde_json::to_vec_pretty(&serde_json::json!({
                "llm": serde_json::to_value(&bak_llm).unwrap(),
                "bookmarks": [{"title": "good-bm"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let bak_bytes_before = std::fs::read(&bak).unwrap();

        // Bad main: p1.maxRounds = -1 fails Settings parse, p2 has sole plaintext.
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "llm": {
                    "active": "p1",
                    "providers": {
                        "p1": { "baseUrl": "https://a.test/v1", "maxRounds": -1, "model": "m" },
                        "p2": { "baseUrl": "https://b.test/v1", "apiKey": "sk-main-only", "model": "m" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(prepare_store_path(&path), StorePrepareOutcome::Healthy);

        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let (ok, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok);
        assert_eq!(
            std::fs::read(&bak).unwrap(),
            bak_bytes_before,
            "from_bak commit must NOT rotate corrupt main over good .bak"
        );
        assert_eq!(
            secrets.get(&vacct("provider:p2", "sk-main-only")).as_deref(),
            Some("sk-main-only"),
            "sk-main-only migrated into versioned vault despite bad maxRounds"
        );

        // Bookmark write does not disturb `.bak`.
        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([{"title": "user-bm"}]));
                Ok(())
            })
            .unwrap();

        // Simulate main corruption again -> load recovers from good `.bak`.
        std::fs::write(&path, b"{broken-again").unwrap();
        assert_eq!(
            prepare_store_path(&path),
            StorePrepareOutcome::RestoredFromBackup
        );
        let store2 = AppStore::open_at_path(path.clone());
        let (loaded2, _) = load_raw(&store2);
        let (resolved2, rep2) = resolve_and_migrate_secrets(loaded2, &secrets);
        assert!(rep2.unread_accounts.is_empty());
        assert_eq!(resolved2.active.as_deref(), Some("p_good"));
        assert_eq!(resolved2.providers["p_good"].api_key, good_plain);

        // sk-main-only remains recoverable (vault versioned account + lossless snapshot).
        assert_eq!(
            secrets.get(&vacct("provider:p2", "sk-main-only")).as_deref(),
            Some("sk-main-only")
        );
        let any_snapshot_has_key = corrupt_backups(&dir).iter().any(|(_, p)| {
            std::fs::read_to_string(p).is_ok_and(|t| t.contains("sk-main-only"))
        });
        assert!(any_snapshot_has_key, "lossless quarantine snapshot still holds key");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Also: `.bak` with broken llm is NOT a usable recovery source even if main
    // llm is broken or main JSON is corrupt.
    #[test]
    fn bad_llm_bak_is_rejected_as_recovery_source() {
        let dir = temp_test_dir("bad-bak-llm");
        let path = dir.join(STORE_FILE);
        let bak = bak_path_for(&path);
        std::fs::write(
            &bak,
            br#"{"llm":{"active":"p1","providers":{"p1":{"baseUrl":"https://a.test/v1","maxRounds":-1}}}}"#,
        )
        .unwrap();
        assert!(!is_usable_bak_store_bytes(&std::fs::read(&bak).unwrap()));
        assert!(load_llm_from_bak_path(&path).is_none());

        // Unparseable main + bad-llm `.bak` -> no restore from bad `.bak`.
        std::fs::write(&path, b"{bad-json-main").unwrap();
        assert_ne!(
            prepare_store_path(&path),
            StorePrepareOutcome::RestoredFromBackup
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 4) Explicit delete -> startup -> bookmark -> reopen contract is covered by
    // updated r030_missing_main_resets_to_default_even_when_bak_exists.

    // 5) Sparse save_settings payload preserves omitted sections; explicit
    // `{}` / `""` clear/update per contract; missing model inherits current.
    #[test]
    fn sparse_save_settings_preserves_omitted_and_clears_explicit() {
        let mut current = Settings {
            active: Some("p1".into()),
            search_engine_url: Some("https://s.test?q={}".into()),
            workspace_dir: Some("D:/ws".into()),
            ..Settings::default()
        };
        current.providers.insert(
            "p1".into(),
            ProviderConfig {
                api_key: "sk-p1".into(),
                model: "keep-model".into(),
                ..p_cfg("https://api.openai.com/v1", "sk-p1")
            },
        );
        current.mcp_servers.insert(
            "m1".into(),
            McpServerConfig {
                name: "m".into(),
                url: "http://127.0.0.1:9000/mcp".into(),
                api_key: "m-tok".into(),
            },
        );
        current.mcp_server = McpServerSettings {
            enabled: false,
            host: "127.0.0.1".into(),
            port: 17777,
            api_key: "local-tok-keep".into(),
            ..Default::default()
        };
        current.proxy = ProxySettings {
            mode: ProxyMode::Manual,
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: 7891,
        };
        current.agent_exec = AgentExecSettings {
            mode: crate::agent::exec_mode::ExecutionMode::Manual,
            auto_approve: vec!["click".into()],
        };

        let sparse = serde_json::json!({
            "active": "p1",
            "providers": { "p1": { "baseUrl": "https://api.openai.com/v1", "apiKey": "••••••" } }
        });
        let next = merge_sparse_settings(&current, &sparse).expect("sparse merge ok");
        assert_eq!(next.providers["p1"].model, "keep-model");
        assert_eq!(next.providers["p1"].api_key, "sk-p1");
        assert_eq!(next.mcp_servers.len(), 1, "mcpServers preserved");
        assert_eq!(next.mcp_servers["m1"].api_key, "m-tok");
        assert_eq!(next.mcp_server.api_key, "local-tok-keep");
        assert_eq!(next.mcp_server.port, 17777);
        assert_eq!(
            serde_json::to_value(&next.proxy).unwrap(),
            serde_json::to_value(&current.proxy).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&next.agent_exec).unwrap(),
            serde_json::to_value(&current.agent_exec).unwrap()
        );
        assert_eq!(next.search_engine_url.as_deref(), Some("https://s.test?q={}"));
        assert_eq!(next.workspace_dir.as_deref(), Some("D:/ws"));

        // Explicit mcpServers {} clears map; explicit mcpServer apiKey "" clears token.
        let explicit_clear = serde_json::json!({
            "mcpServers": {},
            "mcpServer": { "apiKey": "" }
        });
        let cleared = merge_sparse_settings(&current, &explicit_clear).expect("explicit clear ok");
        assert!(cleared.mcp_servers.is_empty());
        assert_eq!(cleared.mcp_server.api_key, "");
        assert_eq!(cleared.mcp_server.port, 17777, "omitted port on mcpServer preserved");
        assert!(cleared.providers.contains_key("p1"), "omitted providers preserved");

        // Partial mcpServer without apiKey does NOT clear token; omitted model on
        // NEW provider errors rather than silently writing empty model.
        let partial_mcp = merge_sparse_settings(
            &current,
            &serde_json::json!({ "mcpServer": { "enabled": false } }),
        )
        .unwrap();
        assert_eq!(partial_mcp.mcp_server.api_key, "local-tok-keep");

        let missing_model_err = merge_sparse_settings(
            &current,
            &serde_json::json!({
                "providers": { "brand-new": { "baseUrl": "https://x.test/v1" } }
            }),
        )
        .unwrap_err();
        assert_eq!(missing_model_err.code, AppErrorCode::InvalidInput);
        let explicit_empty_model_err = merge_sparse_settings(
            &current,
            &serde_json::json!({
                "providers": { "p1": { "baseUrl": "https://api.openai.com/v1", "model": "  " } }
            }),
        )
        .unwrap_err();
        assert_eq!(explicit_empty_model_err.code, AppErrorCode::InvalidInput);
    }

    // 6) A -> B rotation, bookmark write keeps `.bak` at A; next settings commit
    // rotates `.bak` off A and GC collects A's vault entry.
    #[test]
    fn non_llm_update_map_keeps_bak_ref_to_a_until_next_settings_commit() {
        let dir = temp_test_dir("gc-non-llm-bak");
        let path = dir.join(STORE_FILE);
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let secrets = MockSecretStore::new();

        let mut v1 = Settings {
            active: Some("p1".into()),
            ..Default::default()
        };
        v1.providers.insert("p1".into(), p_cfg("https://a.test/v1", "sk-key-A"));
        commit_settings_transaction(&Settings::default(), &v1, &store, &mirror, &secrets, false)
            .unwrap();
        let mut v2 = mirror.0.lock().clone();
        v2.providers.get_mut("p1").unwrap().api_key = "sk-key-B".into();
        commit_settings_transaction(&v1, &v2, &store, &mirror, &secrets, false).unwrap();

        let bak = bak_path_for(&path);
        assert!(std::fs::read_to_string(&bak).unwrap().contains(&vref("provider:p1", "sk-key-A")));
        let vacct_a = vacct("provider:p1", "sk-key-A");
        assert_eq!(secrets.get(&vacct_a).as_deref(), Some("sk-key-A"));

        // Bookmark update_map: main llm unchanged -> `.bak` untouched, A protected.
        let bak_bytes = std::fs::read(&bak).unwrap();
        store
            .update_map(|m| {
                m.insert("bookmarks".into(), serde_json::json!([{"id": 1}]));
                Ok(())
            })
            .unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), bak_bytes, ".bak still references A");
        assert_eq!(secrets.get(&vacct_a).as_deref(), Some("sk-key-A"));

        // Next settings commit rotates `.bak` to main(B) -> A unreferenced -> GC.
        let cur3 = mirror.0.lock().clone();
        let mut v3 = cur3.clone();
        v3.search_engine_url = Some("https://s.test/?q={}".into());
        commit_settings_transaction(&cur3, &v3, &store, &mirror, &secrets, false).unwrap();
        assert_eq!(secrets.get(&vacct_a), None, "A collected once out of main and .bak");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 7) Unread keyring ref: first startup fails get_secret -> retry_needed set,
    // background/ensure retry path heals without restart and fills key; user
    // new non-empty key is never overwritten by late heal.
    #[test]
    fn unread_secret_retry_heals_and_never_overwrites_user_new_key() {
        let dir = temp_test_dir("unread-retry");
        let path = dir.join(STORE_FILE);
        let plain1 = "sk-vault-original-p1";
        let plain2 = "sk-vault-original-p2";
        let va1 = vacct("provider:p1", plain1);
        let va2 = vacct("provider:p2", plain2);
        let secrets = MockSecretStore::with_pairs(&[
            (va1.as_str(), plain1),
            (va2.as_str(), plain2),
        ]);
        secrets.fail_get_for(&va1);
        secrets.fail_get_for(&va2);

        let mut on_disk = Settings {
            active: Some("p1".into()),
            ..Settings::default()
        };
        on_disk.providers.insert("p1".into(), p_cfg("https://a.test/v1", &vref("provider:p1", plain1)));
        on_disk.providers.insert("p2".into(), p_cfg("https://b.test/v1", &vref("provider:p2", plain2)));
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({ "llm": on_disk })).unwrap(),
        )
        .unwrap();

        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let (ok1, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(!ok1);
        assert!(store.secret_retry_needed(), "unread refs must keep retry flag set");
        assert!(!store.settings_mirror_stale(), "mirror itself loaded from disk");
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "");

        // Vault heals p1 -> retry via sync_settings_mirror_from_store recovers it
        // into memory and removes only p1 from unread set.
        secrets.heal_get_for(&va1);
        let (ok2, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(!ok2, "p2 still unread -> retry still needed");
        assert_eq!(mirror.0.lock().providers["p1"].api_key, plain1);
        assert!(mirror.unread_secret_refs().contains_key("provider:p2"));
        assert!(!mirror.unread_secret_refs().contains_key("provider:p1"));
        assert!(store.secret_retry_needed());

        // User enters a NEW non-empty key for p2 in memory before late vault heal
        // of old p2 ref: heal must not overwrite it.
        mirror.0.lock().providers.get_mut("p2").unwrap().api_key = "sk-user-typed-new-p2".into();
        secrets.heal_get_for(&va2);
        let (ok3, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok3);
        assert_eq!(
            mirror.0.lock().providers["p2"].api_key,
            "sk-user-typed-new-p2",
            "late heal never overwrites user-entered non-empty key"
        );
        assert!(mirror.unread_secret_refs().is_empty());
        assert!(!store.secret_retry_needed());

        // Also verify a committed user replacement on unread key survives retry:
        // fresh unread on p1 then commit new key via transaction.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unread_user_committed_new_key_survives_late_retry() {
        let dir = temp_test_dir("unread-commit-new");
        let path = dir.join(STORE_FILE);
        let old_plain = "sk-old-unread";
        let old_vacct = vacct("provider:p1", old_plain);
        let secrets = MockSecretStore::with_pairs(&[(old_vacct.as_str(), old_plain)]);
        secrets.fail_get_for(&old_vacct);

        let mut s = Settings::default();
        s.providers.insert("p1".into(), p_cfg("https://a.test/v1", &vref("provider:p1", old_plain)));
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!({ "llm": s })).unwrap(),
        )
        .unwrap();
        let store = AppStore::open_at_path(path.clone());
        let mirror = SettingsState::new();
        let (ok, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(!ok && store.secret_retry_needed());

        // User saves new non-empty key while old ref unread.
        let current = mirror.0.lock().clone();
        let mut next = current.clone();
        next.providers.get_mut("p1").unwrap().api_key = "sk-user-replacement".into();
        commit_settings_transaction(&current, &next, &store, &mirror, &secrets, false).unwrap();
        assert!(!mirror.unread_secret_refs().contains_key("provider:p1"));

        secrets.heal_get_for(&old_vacct);
        let (ok2, _) = sync_settings_mirror_from_store(&store, &mirror, &secrets);
        assert!(ok2);
        assert_eq!(mirror.0.lock().providers["p1"].api_key, "sk-user-replacement");
        assert!(!store.secret_retry_needed());

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 8) Field-level setters merge onto latest disk llm written by another
    // instance instead of overwriting whole llm from stale local mirror.
    #[test]
    fn field_setters_merge_latest_disk_llm_across_instances() {
        let dir = temp_test_dir("field-setter-cross-instance");
        let path = dir.join(STORE_FILE);
        let store_a = AppStore::open_at_path(path.clone());
        let mirror_a = SettingsState::new();
        let secrets = MockSecretStore::new();

        let mut initial = Settings::default();
        initial.providers.insert("p1".into(), p_cfg("https://a.test/v1", "sk-p1-init"));
        commit_settings_transaction(&Settings::default(), &initial, &store_a, &mirror_a, &secrets, false)
            .unwrap();
        // Load mirror_a with initial state; now another instance writes B.
        let other_store = AppStore::open_at_path(path.clone());
        let other_mirror = SettingsState::new();
        let mut by_b = initial.clone();
        // B picks p1 and creates p_new; stale A then picks p_new (not a no-op
        // on latest disk, so must commit true and merge B's provider/key).
        by_b.active = Some("p1".into());
        by_b.providers.get_mut("p1").unwrap().api_key = "sk-p1-from-B".into();
        by_b.providers.insert("p_new".into(), p_cfg("https://new.test/v1", "sk-new-from-B"));
        commit_settings_transaction(&initial, &by_b, &other_store, &other_mirror, &secrets, false)
            .unwrap();

        // Stale mirror_a (does not know B's providers/key) sets workspace + active.
        assert!(set_workspace_dir_inner(&store_a, &mirror_a, &secrets, "D:/ws-new".into()).is_ok());
        assert!(set_active_provider_inner(&store_a, &mirror_a, &secrets, "p_new").unwrap());

        let fresh = AppStore::open_at_path(path.clone());
        let (disk_raw, _) = load_raw(&fresh);
        let (resolved, rep) = resolve_and_migrate_secrets(disk_raw, &secrets);
        assert!(rep.unread_accounts.is_empty());
        assert_eq!(resolved.workspace_dir.as_deref(), Some("D:/ws-new"));
        assert_eq!(resolved.active.as_deref(), Some("p_new"));
        assert!(resolved.providers.contains_key("p_new"), "B's provider not lost");
        assert_eq!(resolved.providers["p1"].api_key, "sk-p1-from-B", "B's key not rolled back");
        let ma = mirror_a.0.lock();
        assert_eq!(ma.providers["p1"].api_key, "sk-p1-from-B");
        assert!(ma.providers.contains_key("p_new"));
        assert_eq!(ma.workspace_dir.as_deref(), Some("D:/ws-new"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // 9) URL canonicalization equivalence / non-equivalence for base & MCP URLs.
    #[test]
    fn canonical_base_and_mcp_urls_match_http_semantics() {
        let base_a = canonical_base_url("https://api.example.com/v1");
        assert_eq!(base_a, canonical_base_url("HTTPS://API.EXAMPLE.COM:443/v1/"));
        assert_eq!(base_a, canonical_base_url("https://api.example.com/v1/chat/completions"));
        assert_eq!(base_a, canonical_base_url("https://api.example.com/v1#frag"));
        assert_ne!(base_a, canonical_base_url("https://other.example.com/v1"));
        assert_ne!(base_a, canonical_base_url("https://api.example.com/v2"));
        assert_ne!(
            base_a,
            canonical_base_url("https://api.example.com/v1?api-version=2024-06-01")
        );
        assert_ne!(
            canonical_base_url("https://api.example.com/v1?api-version=1"),
            canonical_base_url("https://api.example.com/v1?api-version=2")
        );
        // Query containing '/chat/completions/' or trailing '/' must not be trimmed.
        assert_eq!(
            canonical_base_url("https://x.test/v1?next=/chat/completions/"),
            canonical_base_url("https://X.TEST:443/v1?next=/chat/completions/#f")
        );
        assert_ne!(
            canonical_base_url("https://x.test/v1?next=/chat/completions/"),
            canonical_base_url("https://x.test/v1?next=/chat/completions")
        );

        // MCP URL: trailing slash kept as distinct route.
        assert_ne!(canonical_mcp_url("https://h.test/mcp"), canonical_mcp_url("https://h.test/mcp/"));
        assert_eq!(
            canonical_mcp_url("HTTPS://H.TEST:443/mcp#frag"),
            canonical_mcp_url("https://h.test/mcp")
        );
        assert_eq!(
            canonical_mcp_url("  http://127.0.0.1:8080/mcp?token=a  "),
            canonical_mcp_url("http://127.0.0.1:8080/mcp?token=a")
        );
        assert_ne!(
            canonical_mcp_url("http://127.0.0.1:8080/mcp?token=a"),
            canonical_mcp_url("http://127.0.0.1:8080/mcp?token=b")
        );

        // Sentinel acceptance end-to-end via merge_settings for equivalent URLs.
        let mut current = Settings::default();
        current.providers.insert(
            "p1".into(),
            p_cfg("https://api.example.com/v1", "sk-key"),
        );
        let mut sent = current.clone();
        sent.providers.get_mut("p1").unwrap().base_url =
            "HTTPS://API.EXAMPLE.COM:443/v1/chat/completions/#frag".into();
        sent.providers.get_mut("p1").unwrap().api_key = KEY_SENTINEL.into();
        merge_settings(&mut current, sent).expect("equivalent base URL allows sentinel");
        assert_eq!(current.providers["p1"].api_key, "sk-key");
    }
}

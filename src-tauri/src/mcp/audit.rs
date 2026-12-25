//! Audit log for the local MCP server.
//!
//! Every `tools/call` handled by [`super::tools::BrowserMcp`] is recorded here:
//! tool name, a redacted/truncated snapshot of its arguments, success/error,
//! duration and the calling client. The log lives in memory as a bounded ring
//! (latest `auditLogMaxEntries` entries, default 100) and can optionally be
//! persisted to a JSONL file under the app data dir (one entry per line).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::storage::SettingsState;

/// Default number of audit entries kept in memory.
pub const DEFAULT_AUDIT_MAX_ENTRIES: u32 = 100;
/// Upper bound accepted from settings — the log is meant for inspection, not
/// as an unbounded archive.
pub const MAX_AUDIT_MAX_ENTRIES: u32 = 5000;

const AUDIT_FILE: &str = "mcp-audit-log.jsonl";
const MAX_ARG_CHARS: usize = 2000;
const MAX_ERROR_CHARS: usize = 500;

/// One audited MCP tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    /// Monotonic id, unique within the current process (and across reloads of
    /// the persisted file).
    pub id: u64,
    /// Unix time in milliseconds when the call completed.
    pub time: u64,
    pub tool: String,
    /// Sanitized JSON preview of the tool arguments.
    pub arguments: String,
    pub ok: bool,
    /// Error summary when `ok` is false.
    pub error: Option<String>,
    pub duration_ms: u64,
    /// Calling MCP client (`name version`) when the client reported one.
    pub client: Option<String>,
}

/// Tauri-managed audit log state.
pub struct McpAuditLog {
    entries: Mutex<VecDeque<AuditEntry>>,
    next_id: AtomicU64,
    /// Whether the persisted file has been read into memory (once per run;
    /// only attempted while persisting is enabled).
    persisted_loaded: AtomicBool,
    /// Serializes load/merge/write/clear cycles. Without it two concurrent
    /// first calls raced past `persisted_loaded` and the second overwrote the
    /// on-disk history with a one-entry buffer.
    io_lock: Mutex<()>,
}

impl Default for McpAuditLog {
    fn default() -> Self {
        Self::new()
    }
}

impl McpAuditLog {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            next_id: AtomicU64::new(1),
            persisted_loaded: AtomicBool::new(false),
            io_lock: Mutex::new(()),
        }
    }

    fn max_entries(app: &AppHandle) -> usize {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.audit_log_max_entries)
            .unwrap_or(DEFAULT_AUDIT_MAX_ENTRIES)
            .clamp(1, MAX_AUDIT_MAX_ENTRIES) as usize
    }

    fn persist_enabled(app: &AppHandle) -> bool {
        app.try_state::<SettingsState>()
            .map(|s| s.0.lock().mcp_server.audit_log_persist)
            .unwrap_or(false)
    }

    /// Read the persisted file once when persistence is enabled. Only fills an
    /// empty in-memory buffer: if the user flips persistence on mid-session the
    /// current memory entries stay authoritative and the next write replaces
    /// the file with them.
    fn ensure_persisted_loaded(&self, app: &AppHandle) {
        if !Self::persist_enabled(app) {
            return;
        }
        let _guard = self.io_lock.lock();
        self.ensure_persisted_loaded_locked(app);
    }

    /// Caller must hold `io_lock`.
    fn ensure_persisted_loaded_locked(&self, app: &AppHandle) {
        if !Self::persist_enabled(app) {
            return;
        }
        if self.persisted_loaded.load(Ordering::SeqCst) {
            return;
        }
        let mut loaded: Vec<AuditEntry> = audit_file(app)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| {
                text.lines()
                    .filter_map(|line| serde_json::from_str::<AuditEntry>(line.trim()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let max = Self::max_entries(app);
        if loaded.len() > max {
            loaded.drain(..loaded.len() - max);
        }
        if !loaded.is_empty() {
            let max_id = loaded.iter().map(|e| e.id).max().unwrap_or(0);
            self.next_id.fetch_max(max_id + 1, Ordering::SeqCst);
            let mut entries = self.entries.lock();
            if entries.is_empty() {
                entries.extend(loaded);
            }
        }
        // Only mark loaded after the merge finishes: another thread that saw
        // the flag early used to append to an empty buffer and overwrite the
        // persisted history on its next write.
        self.persisted_loaded.store(true, Ordering::SeqCst);
    }
}

/// Append an entry to the bounded log (and to disk when persistence is on).
/// Disk errors are logged, never allowed to fail the tool call.
pub fn record(app: &AppHandle, mut entry: AuditEntry) {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return;
    };
    // One lock across load → append → write makes concurrent calls (and
    // clear/sync_settings) strictly serialized, so an older snapshot can never
    // rename over a newer one or race the initial load.
    let _io = state.io_lock.lock();
    state.ensure_persisted_loaded_locked(app);
    entry.id = state.next_id.fetch_add(1, Ordering::SeqCst);
    if entry.time == 0 {
        entry.time = now_ms();
    }
    let max = McpAuditLog::max_entries(app);
    let persist = McpAuditLog::persist_enabled(app);
    let mut entries = state.entries.lock();
    push_bounded(&mut entries, entry, max);
    if !persist {
        return;
    }
    let Some(path) = audit_file(app) else {
        return;
    };
    let snapshot: Vec<AuditEntry> = entries.iter().cloned().collect();
    if let Err(e) = write_entries(&path, &snapshot) {
        log::warn!("MCP audit log: failed to persist: {}", e);
    }
}

/// Snapshot for the UI, newest first.
pub fn snapshot(app: &AppHandle) -> Vec<AuditEntry> {
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return Vec::new();
    };
    state.ensure_persisted_loaded(app);
    let max = McpAuditLog::max_entries(app);
    let mut entries = state.entries.lock();
    while entries.len() > max {
        entries.pop_front();
    }
    entries.iter().rev().cloned().collect()
}

/// Apply audit-log settings immediately after they change: when persistence is
/// on, load an existing file (if the buffer is still empty), trim the buffer
/// to the configured maximum and write the file so turning the switch on or
/// lowering the limit is reflected without waiting for the next tool call.
pub fn sync_settings(app: &AppHandle) {
    if !McpAuditLog::persist_enabled(app) {
        return;
    }
    let Some(state) = app.try_state::<McpAuditLog>() else {
        return;
    };
    let _io = state.io_lock.lock();
    state.ensure_persisted_loaded_locked(app);
    let max = McpAuditLog::max_entries(app);
    let mut entries = state.entries.lock();
    // Trim the in-memory ring too, not just the copy written to disk — the
    // comment promised this but the old code only trimmed the clone.
    while entries.len() > max {
        entries.pop_front();
    }
    let trimmed: Vec<AuditEntry> = entries.iter().cloned().collect();
    if trimmed.is_empty() {
        return;
    }
    let Some(path) = audit_file(app) else {
        return;
    };
    if let Err(e) = write_entries(&path, &trimmed) {
        log::warn!("MCP audit log: failed to persist: {}", e);
    }
}

/// Clear memory and delete the persisted file (if any).
pub fn clear(app: &AppHandle) -> Result<(), String> {
    // Hold the io lock across memory clear + file removal so a concurrent
    // record() cannot append into the old buffer and write it back after the
    // file was deleted (or have its fresh entry removed).
    let state = app.try_state::<McpAuditLog>();
    let _io = state.as_ref().map(|s| s.io_lock.lock());
    if let Some(state) = state.as_ref() {
        state.entries.lock().clear();
        // Do not reload the just-deleted file on the next read.
        state.persisted_loaded.store(true, Ordering::SeqCst);
    }
    if let Some(path) = audit_file(app) {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除审计日志文件失败: {}", e)),
        }
    }
    Ok(())
}

/// The UI command: return the newest entries first.
#[tauri::command]
pub fn get_mcp_audit_log(app: AppHandle) -> Vec<AuditEntry> {
    snapshot(&app)
}

/// The UI command: clear the in-memory log and remove the persisted file.
#[tauri::command]
pub fn clear_mcp_audit_log(app: AppHandle) -> Result<(), crate::error::AppError> {
    clear(&app).map_err(crate::error::AppError::from)
}

/// Build the argument preview stored in an audit entry: sensitive keys are
/// masked and the JSON string is capped so a huge `evaluate` expression or
/// pasted document cannot bloat the log.
pub fn summarize_arguments(
    tool: &str,
    args: Option<&serde_json::Map<String, serde_json::Value>>,
) -> String {
    let Some(args) = args else {
        return "{}".into();
    };
    let mut value = serde_json::Value::Object(args.clone());
    redact_sensitive(&mut value, false);
    // Filling text fields / answering a page prompt may carry credentials even
    // though the key is just `value` — mask it for those tools so passwords
    // and OTPs never land in the audit log.
    if matches!(
        tool,
        "fill_element" | "type_text" | "type" | "fill" | "set_dialog_response"
    ) {
        if let Some(obj) = value.as_object_mut() {
            for key in ["value", "text"] {
                if obj.contains_key(key) {
                    obj.insert(key.into(), serde_json::Value::String("••••••".into()));
                }
            }
        }
    }
    // URLs anywhere in the arguments (presigned download links, magic-login
    // URLs) lose userinfo/query before being persisted.
    redact_urls_in_value(&mut value);
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    if text.len() <= MAX_ARG_CHARS {
        text
    } else {
        format!("{}…", crate::truncate_utf8(&text, MAX_ARG_CHARS))
    }
}

/// Truncate an error/result summary for storage, scrubbing any embedded URL
/// (download failures echo the signed URL with its query token) first.
pub fn truncate_error(text: &str) -> String {
    let cleaned = crate::llm::openai::redact_urls(text);
    if cleaned.len() <= MAX_ERROR_CHARS {
        cleaned
    } else {
        format!("{}…", crate::truncate_utf8(&cleaned, MAX_ERROR_CHARS))
    }
}

fn redact_urls_in_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) if s.contains("http://") || s.contains("https://") => {
            *s = crate::llm::openai::redact_urls(s);
        }
        serde_json::Value::Object(map) => {
            for child in map.values_mut() {
                redact_urls_in_value(child);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items.iter_mut() {
                redact_urls_in_value(child);
            }
        }
        _ => {}
    }
}

fn is_sensitive_key(lower: &str) -> bool {
    let compact: String = lower
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect();
    compact.contains("password")
        || compact.contains("passwd")
        || compact.contains("secret")
        || compact.contains("token")
        || compact.contains("apikey")
        || compact.contains("authorization")
        || compact.contains("cookie")
        || compact.contains("credential")
        || compact == "otp"
}

fn redact_sensitive(value: &mut serde_json::Value, in_sensitive: bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let lower = key.to_ascii_lowercase();
                let sensitive = in_sensitive || is_sensitive_key(&lower);
                if sensitive && !child.is_object() && !child.is_array() {
                    *child = serde_json::Value::String("••••••".into());
                } else {
                    redact_sensitive(child, sensitive);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_sensitive(item, in_sensitive);
            }
        }
        _ => {}
    }
}

fn push_bounded(entries: &mut VecDeque<AuditEntry>, entry: AuditEntry, max: usize) {
    while entries.len() >= max {
        entries.pop_front();
    }
    entries.push_back(entry);
}

fn audit_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_data_dir().ok().map(|dir| dir.join(AUDIT_FILE))
}

fn write_entries(path: &Path, entries: &[AuditEntry]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut data = String::new();
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        data.push_str(&line);
        data.push('\n');
    }
    let tmp = path.with_extension("jsonl.tmp");
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Current unix time in milliseconds (for callers assembling entries).
pub fn timestamp_ms() -> u64 {
    now_ms()
}

/// Duration as milliseconds (saturating).
pub fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, tool: &str, ok: bool) -> AuditEntry {
        AuditEntry {
            id,
            time: id,
            tool: tool.into(),
            arguments: "{}".into(),
            ok,
            error: if ok { None } else { Some("boom".into()) },
            duration_ms: 1,
            client: None,
        }
    }

    #[test]
    fn the_ring_keeps_only_the_latest_max_entries() {
        let mut q = VecDeque::new();
        for id in 1..=5 {
            push_bounded(&mut q, entry(id, "click_element", true), 3);
        }
        let ids: Vec<u64> = q.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![3, 4, 5]);
        // Sanity: max 1 also works and never overflows.
        let mut q = VecDeque::new();
        for id in 1..=2 {
            push_bounded(&mut q, entry(id, "scroll", true), 1);
        }
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, 2);
    }

    #[test]
    fn arguments_are_redacted_truncated_and_never_break_utf8() {
        let args = serde_json::json!({
            "url": "https://example.com",
            "apiKey": "super-secret",
            "nested": { "Authorization": "Bearer abc", "note": "ok" },
            "value": "typed"
        });
        let obj = args.as_object().unwrap();
        let summary = summarize_arguments("fill_element", Some(obj));
        assert!(!summary.contains("super-secret"), "{summary}");
        assert!(!summary.contains("Bearer abc"), "{summary}");
        assert!(!summary.contains("typed"), "{summary}");
        assert!(summary.contains("example.com"), "{summary}");
        assert!(summary.contains("••••••"), "{summary}");

        let big = serde_json::json!({ "expression": "中".repeat(2000) });
        let summary = summarize_arguments("evaluate", big.as_object());
        assert!(summary.len() <= MAX_ARG_CHARS + 4, "len {}", summary.len());
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn persisted_file_round_trips_and_ignores_bad_lines() {
        let dir = std::env::temp_dir().join(format!(
            "xbr-audit-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audit.jsonl");
        let entries = vec![entry(1, "navigate", true), entry(2, "click_element", false)];
        write_entries(&path, &entries).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}not-json\n")).unwrap();
        let loaded: Vec<AuditEntry> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        assert_eq!(loaded, entries);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
